use super::components::{
    action_row, button_row, choice_row, combo_row_enabled, combo_row_enabled_sub,
    combo_row_width, compact_btn, dimmed_card, grouped_card, grouped_card_with_dividers,
    hand_btn_wide, info_row, section_title, stepper_row, toggle_row, UiColors,
    DYNAMIC_COMBO_MIN_WIDTH,
};
use super::home_page::HomeContext;
use crate::app::drafts::{Draft, GpuOffsets};
use crate::features::{
    charge_limit, devices, display, drivers, hotkeys, keep_awake, schedule, touchpad,
};
use crate::hardware::privileged;
use crate::i18n::{t, tf};
use crate::maintenance::backup;
use crate::native::{registry, win32};
use crate::reactor::{build_diagnostics, RefreshQueue};
use crate::state::{
    collect_domain_patch, collect_live_snapshot, collect_snapshot, domain_for_page,
    read_appearance, AppSnapshot, DomainPatch, LiveSnapshot, SnapshotDomain,
};
use super::snapshot_policy::{RefreshKind, choose_refresh};
use crate::ui::osd_window;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows_reactor::*;

static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);

pub fn is_open() -> bool {
    crate::runtime::window_state::main_open()
}

pub fn focus_live() {
    let h = MAIN_HWND.load(Ordering::SeqCst);
    if h != 0 {
        win32::focus_hwnd(h);
    }
}

thread_local! {
    static MAIN_SENDER: RefCell<Option<LocalSender<MainMsg>>> = const { RefCell::new(None) };
}

/// Event-driven wakeup for MainWindow when a WMI key or power event changes state (0% idle CPU).
pub fn notify_external_refresh() {
    MAIN_SENDER.with(|s| {
        if let Some(tx) = s.borrow().as_ref() {
            let _ = tx.send(MainMsg::ExternalRefresh);
        }
    });
}

const HOTKEY_IDS: &[(&str, &str)] = &[
    ("Nothing", "Nothing"),
    ("MagicDeck", "MagicDeck 主窗口"),
    ("WinClipboard", "系统剪贴板 (Win+V)"),
    ("MemoryTrim", "一键整理内存"),
    ("BlackCurtain", "黑屏幕布"),
    ("GpuCycle", "切换显卡模式"),
    ("ExternalOnly", "仅外接显示器"),
    ("Calculator", "Calculator"),
    ("TaskManager", "Task Manager"),
    ("Snipping", "Screen snip"),
    ("Settings", "Windows Settings"),
    ("Explorer", "File Explorer"),
];

pub(super) fn hotkey_label(id: &str) -> String {
    if id.eq_ignore_ascii_case("Custom") {
        return t("Custom");
    }
    HOTKEY_IDS
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(id))
        .map(|(_, l)| t(l))
        .unwrap_or_else(|| t("Nothing"))
}

fn hotkey_key_slot(key: &str) -> Option<usize> {
    match key {
        "F10" => Some(0),
        "F11" => Some(1),
        "F12" => Some(2),
        _ => None,
    }
}

fn hotkey_combo_index(action: &str) -> usize {
    if action.eq_ignore_ascii_case("Custom") {
        HOTKEY_IDS.len()
    } else {
        HOTKEY_IDS
            .iter()
            .position(|(id, _)| id.eq_ignore_ascii_case(action))
            .unwrap_or(0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KbAutoMode {
    Off,
    FollowTheme,
    Schedule,
}

const KB_AUTO_MODE_OPTIONS: [KbAutoMode; 3] = [
    KbAutoMode::Off,
    KbAutoMode::FollowTheme,
    KbAutoMode::Schedule,
];

const KB_SCHEDULE_LEVELS: [&str; 2] = ["Dim", "Bright"];

fn kb_auto_mode_from_flags(theme_enabled: bool, schedule_enabled: bool) -> KbAutoMode {
    if theme_enabled {
        KbAutoMode::FollowTheme
    } else if schedule_enabled {
        KbAutoMode::Schedule
    } else {
        KbAutoMode::Off
    }
}

fn tr_ui(en: &'static str, zh: &'static str, ru: &'static str) -> String {
    match crate::i18n::resolved_lang() {
        "zh" => zh.to_string(),
        "ru" => ru.to_string(),
        _ => en.to_string(),
    }
}

#[derive(Clone, PartialEq)]
pub struct MainInput {
    pub refresh_seq: u64,
    pub nav_seq: u64,
    pub start_page: Option<String>,
    pub icon_path: PathBuf,
    pub logo_path: PathBuf,
    pub on_refresh: Callback<()>,
    pub on_open_uninstall: Callback<()>,
}

#[derive(Clone)]
pub enum MainMsg {
    Navigate(Option<String>),
    NavigationSelected(Option<String>),
    ReturnToSecurity,
    FocusSecurityRuleAction(u8),
    TickSensors,
    ExternalRefresh,
    SnapshotReady(AppSnapshot),
    DomainPatchReady { gen: u64, patch: DomainPatch },
    TelemetryReady(LiveSnapshot),
    TrayRestartDone(Result<String, String>),
    BootstrapSlow,
    RetryBootstrap,
    // Keep awake
    KeepAwakeChoice(usize),
    ToggleKeepScreenOn(bool),
    ToggleKeepAppsActive(bool),
    ToggleRemoteMode(bool),
    ToggleLidAc(bool),
    ToggleLidDc(bool),
    // Charge limit
    ChargePreset(&'static str),
    ChargePresetDone { preset: &'static str, res: Result<(), String> },
    ToggleChargeOnce(bool),
    ChargeOnceDone(Result<(), String>),
    ToggleChargeTurbo(bool),
    OpenBatteryReport,
    BatteryReportDone(Result<(), String>),
    // Power tuning (CPU Turbo Boost, S0->S4 sleep, Battery Saver, Battery Auto-Saver)
    CpuTurboMode(&'static str),
    IgpuMode(&'static str),
    TogglePowerUnlock(bool),
    ToggleAdaptiveBrightness(bool),
    SleepHibernateDc(u32),
    SleepHibernateDcIdx(Option<usize>),
    BatterySaverThreshold(u32),
    BatterySaverThresholdIdx(Option<usize>),
    ToggleAutoSaver(bool),
    ToggleAutoSaverTurbo(bool),
    AutoSaverDimDelta(u32),
    AutoSaverDimDeltaIdx(Option<usize>),
    // App Auto-Profiles
    ToggleAppProfiles(bool),
    AddAppProfile,
    AppProfilePicked(Option<String>),
    RemoveAppProfile(String),
    // Fan Noise Diagnostics
    RunFanDiagnostics,
    FanDiagnosticsDone(crate::features::fan_diagnostics::FanDiagnosticsReport),
    ApplyFanDiagFix(String),
    // Keyboard
    KbLight(&'static str),
    KbTimeout(&'static str),
    KbAutoModeSelect(Option<usize>),
    KbScheduleStart(Option<usize>),
    KbScheduleEnd(Option<usize>),
    KbScheduleLevelIdx(Option<usize>),
    KbThemeLight(Option<usize>),
    KbThemeDark(Option<usize>),
    ToggleKbOffOnLock(bool),
    ToggleKbOffOnLowBattery(bool),
    // Fn & Hotkeys
    FnMode(&'static str),
    HotkeyComboSelect { key: &'static str, idx: Option<usize> },
    HotkeyChooseProgram(&'static str),
    HotkeyProgramPicked { key: &'static str, path: Option<String> },
    // Touchpad
    TouchpadVibration(&'static str),
    TouchpadPress(&'static str),
    TouchpadBrightnessEdge(bool),
    TouchpadVolumeEdge(bool),
    TouchpadKnuckle(bool),
    // Sound
    SetSpatialAudio(bool),
    // Display
    DisplayRateHz(Option<u32>),
    ColorMode(&'static str),
    ToggleNativeWhite(bool),
    ToggleExternalOnly(bool),
    ShowBlackCurtain,
    ToggleDrr(bool),
    ShadowBoost(&'static str),
    PickIccProfile,
    IccProfilePicked(Option<String>),
    ResetIccProfile,
    // Power mode
    PerfMode(&'static str),
    PerfModeDone { mode: &'static str, res: Result<(), String> },
    TogglePerfRestoreOnAc(bool),
    WinPowerMode(&'static str),
    // Graphics (GPU MUX)
    GpuMode(&'static str),
    GpuModeDone(Result<bool, String>),
    // Cooling
    ToggleFanFull(bool),
    ToggleFanClean(bool),
    ToggleCustomCurve(bool),
    FanPreset(&'static str),
    FanCurvePoint { idx: usize, value: u8 },
    // GPU OC & Power Limits
    GpuOcDraft { core: i32, mem: i32 },
    GpuOcApply,
    GpuOcClocks { core: i32, mem: i32 },
    GpuOcWorkerDone { applied: (i32, i32), result: Result<(), String> },
    ToggleGpuOcBoot(bool),
    ToggleGpuOcGameMode(bool),
    GpuPowerLimits { tgp: u32, temp: u32, cpu: u32 },
    NvFpsLimit(u32),
    NvPowerMode(&'static str),
    RebootNow,
    // Custom charge / Hunter gear / Manual RAM Trim
    CustomChargeStart(u8),
    CustomChargeEnd(u8),
    CustomChargePreset { start: u8, end: u8 },
    CustomChargeName(String),
    OpenCustomChargeEditor(Option<String>),
    CancelCustomChargeEditor,
    SaveCustomCharge,
    SaveAndApplyCustomCharge,
    ApplySavedCustomCharge(String),
    DeleteCustomCharge(String),
    ApplyCustomCharge,
    CustomChargeDone(Result<String, String>),
    CustomChargeDeleted(String, Result<bool, String>),
    HunterGear(u8),
    HunterGearDone { gear: u8, res: Result<(), String> },
    SetRamTrimTier(u8),
    RunRamTrim(u8),
    RamTrimDone(Result<crate::features::memory_trim::MemoryTrimReport, String>),
    // Merged Cleaner, PopupBlocker, Security, AutoTheme & GameMode pages
    Cleaner(super::cleaner_page::CleanerMsg),
    PopupBlocker(super::popup_blocker_page::PopupBlockerMsg),
    PopupReloadDue,
    Security(super::security_page::SecurityMsg),
    AutoTheme(super::auto_theme_page::AutoThemeMsg),
    GameMode(super::game_mode_page::GameModeMsg),
    // Drivers
    LoadDrivers,
    DriversDone(Result<drivers::DriverCatalogResult, String>),
    DownloadDriver { url: String, title: String },
    DriverDownloadDone(Result<drivers::DownloadOutcome, String>),
    CancelDriverDownload,
    BackupDrivers,
    RestoreDrivers,
    RestoreDriversPicked(Option<String>),
    RestoreDriversDone(Result<(usize, bool), String>),
    TickBackup,
    OpenPath(String),
    // System
    ToggleTouchscreen(bool),
    ToggleCamera(bool),
    ToggleMic(bool),
    ToggleTouchpadEnabled(bool),
    ToggleTouchpadMouse(bool),
    ToggleWifi(bool),
    ToggleOsdEnabled(bool),
    ToggleVbs(bool),
    ToggleLidPowerOn(bool),
    PcManagerCompatMode(&'static str),
    TakeoverOemOsd,
    RestoreOemOsd,
    OemOsdDone(Result<String, String>),
    RebootToUefi,
    ResetGpuDriver,
    InstallUpdateNow,
    InstallUpdateDone(Result<String, String>),
    BackupSettingsPicked(Option<String>),
    RestoreSettingsPicked(Option<String>),
    LangSelect(&'static str),
    ThemeSelect(Option<usize>),
    BackdropSelect(&'static str),
    TrayMenuStyle(&'static str),
    RestartTrayDaemon,
    ToggleTrayMiddleTrim(bool),
    OpenTrayCustomize(bool),
    ToggleTrayItem { id: &'static str, visible: bool },
    SetTrayPlacement { id: &'static str, placement: crate::ui::tray_menu::TrayPlacement },
    ApplyCompactTrayLayout,
    DisableAllBackground,
    ToggleStartup(bool),
    BackupSettings,
    RestoreSettings,
    CopyDiagnostics,
    DiagnosticsReady(String),
    ToggleUpdateCheck(bool),
    CheckUpdates,
    UpdatesDone(Result<crate::maintenance::updater::ReleaseCheck, String>),
    OpenUpdateRelease,
    PrivDone(Result<(), String>),
    PrivDoneQuiet(Result<(), String>),
    OpenUninstall,
    ToggleNavPane,
    SetNavPaneOpen(bool),
    DismissError,
    DismissInfo,
    AutoDismissInfo(u64),
}

#[derive(Clone, Copy)]
enum PerformanceWrite {
    Mode(&'static str),
    HunterGear(u8),
}

/// A snapshot becomes accessible only after bootstrap succeeds. The loading
/// view never presents hardware controls; update guards all messages until
/// the real snapshot arrives.
#[derive(Default)]
struct SnapshotSlot(Option<AppSnapshot>);
impl std::ops::Deref for SnapshotSlot {
    type Target = AppSnapshot;
    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("snapshot accessed before initialization")
    }
}
impl std::ops::DerefMut for SnapshotSlot {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_mut().expect("snapshot accessed before initialization")
    }
}

pub struct MainWindow {
    snap: SnapshotSlot,
    page: String,
    last_seq: u64,
    last_nav_seq: u64,
    sensor_timer: Option<ComponentTimer>,
    backup_timer: Option<ComponentTimer>,
    snapshots: RefreshQueue,
    domain_refresh_gen: u64,
    last_full_refresh: Instant,
    bootstrap_deadline: Option<ComponentTimer>,
    bootstrap_slow: bool,
    tray_restart_in_flight: bool,
    gpu_oc_in_flight: bool,
    gpu_oc_draft: Draft<GpuOffsets>,
    error: Option<String>,
    info: Option<String>,
    info_severity: InfoBarSeverity,
    theme_revision: u64,
    kb_auto_revision: u64,
    hotkey_revisions: [u64; 3],
    toast_seq: u64,
    toast_timer: Option<ComponentTimer>,
    driver_profile: drivers::DriverProfile,
    driver_catalog: Option<drivers::DriverCatalogResult>,
    drivers_loading: bool,
    driver_download_cancel: Option<Arc<AtomicBool>>,
    driver_download_worker: Option<std::thread::JoinHandle<()>>,
    battery_report_loading: bool,
    gpu_switching: bool,
    gpu_reboot_needed: bool,
    tray_customize_open: bool,
    update_status: Option<String>,
    update_url: Option<String>,
    update_installing: bool,
    fan_diag_loading: bool,
    fan_diag_report: Option<crate::features::fan_diagnostics::FanDiagnosticsReport>,
    custom_charge_start: u8,
    custom_charge_end: u8,
    custom_charge_editing: bool,
    custom_charge_edit_id: Option<String>,
    custom_charge_name_draft: String,
    charge_writes_pending: u32,
    performance_writes_pending: u32,
    performance_write_queue: VecDeque<PerformanceWrite>,
    performance_write_active: bool,
    ram_trimming: bool,
    oem_osd_busy: bool,
    cleaner_state: super::cleaner_page::CleanerState,
    popup_blocker_state: super::popup_blocker_page::PopupBlockerState,
    popup_detail_loaded: bool,
    popup_detail_dirty: bool,
    popup_reload_timer: Option<ComponentTimer>,
    security_focus_timer: Option<ComponentTimer>,
    security_state: super::security_page::SecurityState,
    auto_theme_state: super::auto_theme_page::AutoThemeState,
    game_mode_state: super::game_mode_page::GameModeState,
    nav_pane_open: bool,
}

fn submit_gpu_oc(
    draft: &mut Draft<GpuOffsets>,
    in_flight: &mut bool,
    offsets: GpuOffsets,
    spawn: impl FnOnce() -> bool,
) -> bool {
    // The completion is dispatched to the UI thread after this handler returns.
    if !spawn() {
        return false;
    }
    draft.mark_submitted(draft.revision(), offsets);
    *in_flight = true;
    true
}

fn start_queued_snapshot(queue: &mut RefreshQueue, spawn: impl FnOnce() -> bool) -> bool {
    if spawn() {
        return true;
    }
    // No completion can arrive for an unstarted read. Release its reservation.
    *queue = RefreshQueue::default();
    false
}

impl Drop for MainWindow {
    fn drop(&mut self) {
        self.security_state.shutdown_scan();
        if let Some(cancel) = self.driver_download_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        // The window process may exit immediately below. Give an interrupted
        // transfer a bounded opportunity to remove its staged partial file.
        if let Some(worker) = self.driver_download_worker.take() {
            let deadline = Instant::now() + Duration::from_secs(8);
            while !worker.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            if worker.is_finished() { let _ = worker.join(); }
        }
        crate::runtime::window_state::set_main_open(false);
        MAIN_HWND.store(0, Ordering::SeqCst);
        MAIN_SENDER.with(|s| *s.borrow_mut() = None);
        win32::signal_show_event("Local\\MagicDeckHudPreviewOff");
        win32::note_gpu_consumer_idle();
        if crate::reactor::is_window_only_mode() {
            crate::features::cleaner::request_cancel();
            crate::features::cleaner::wait_for_active_writes(std::time::Duration::from_secs(8));
            win32::signal_show_event("Local\\MagicDeckRefresh");
            if !super::setup_window::is_open() {
                unsafe {
                    let _ = windows::Win32::System::Threading::TerminateProcess(
                        windows::Win32::System::Threading::GetCurrentProcess(),
                        0,
                    );
                }
            }
        }
    }
}

impl Component for MainWindow {
    type Input = MainInput;
    type Message = MainMsg;

    fn create(input: &MainInput, ctx: &ComponentContext<Self>) -> Self {
        win32::set_efficiency_mode(false);
        crate::runtime::window_state::set_main_open(true);
        MAIN_SENDER.with(|s| *s.borrow_mut() = Some(ctx.sender()));
        let _ = ctx.run_window(move |raw| {
            let h = raw.as_raw() as isize;
            MAIN_HWND.store(h, Ordering::SeqCst);
            crate::runtime::window_state::set_main_hwnd(h);
            win32::focus_hwnd(h);
            MainMsg::Navigate(None)
        });
        // No periodic work or hardware state is read synchronously before the
        // first frame; begin sensor polling only after real data arrives.
        let backup_timer = None;
        let initial_page = normalize_page(input.start_page.as_deref().unwrap_or("home"));
        let (update_status, update_url) =
            match crate::maintenance::updater::cached_available_update() {
                Some((tag, url)) => (Some(tf("Version {0} is out", &[&tag])), Some(url)),
                None => (None, None),
            };
        let snap = SnapshotSlot::default();
        let saved_profile = charge_limit::read_custom_profile();
        let (custom_charge_start, custom_charge_end) = saved_profile
            .as_ref()
            .map(|p| (p.start, p.end))
            .unwrap_or((50, 80));
        let custom_charge_name_draft = saved_profile
            .as_ref()
            .map(|p| p.name.clone())
            .unwrap_or_default();
        let mut snapshots = RefreshQueue::default();
        let sensor_timer = if snapshots.request(false)
            && !Self::start_snapshot(ctx, &mut snapshots, RefreshKind::Bootstrap)
        {
            Some(ctx.set_timeout(Duration::from_secs(3), MainMsg::RetryBootstrap))
        } else {
            None
        };
        let nav_pane_open =
            registry::read_hkcu_flag(registry::H_SUPER_KEY, "Ui.NavPaneOpen").unwrap_or(true);
        let this = Self {
            snap,
            page: initial_page,
            last_seq: input.refresh_seq,
            last_nav_seq: input.nav_seq,
            sensor_timer,
            backup_timer,
            snapshots,
            domain_refresh_gen: 0,
            last_full_refresh: Instant::now(),
            bootstrap_deadline: Some(ctx.set_timeout(Duration::from_secs(8), MainMsg::BootstrapSlow)),
            bootstrap_slow: false,
            tray_restart_in_flight: false,
            gpu_oc_in_flight: false,
            gpu_oc_draft: Draft::default(),
            error: None,
            info: None,
            info_severity: InfoBarSeverity::Informational,
            theme_revision: 0,
            kb_auto_revision: 0,
            hotkey_revisions: [0; 3],
            toast_seq: 0,
            toast_timer: None,
            driver_profile: drivers::read_profile(),
            driver_catalog: None,
            drivers_loading: false,
            driver_download_cancel: None,
            driver_download_worker: None,
            battery_report_loading: false,
            gpu_switching: false,
            gpu_reboot_needed: false,
            tray_customize_open: false,
            update_status,
            update_url,
            update_installing: false,
            fan_diag_loading: false,
            fan_diag_report: None,
            custom_charge_start,
            custom_charge_end,
            custom_charge_editing: false,
            custom_charge_edit_id: None,
            custom_charge_name_draft,
            charge_writes_pending: 0,
            performance_writes_pending: 0,
            performance_write_queue: VecDeque::new(),
            performance_write_active: false,
            ram_trimming: false,
            oem_osd_busy: false,
            cleaner_state: Default::default(),
            popup_blocker_state: Default::default(),
            popup_detail_loaded: false,
            popup_detail_dirty: false,
            popup_reload_timer: None,
            security_focus_timer: None,
            security_state: Default::default(),
            auto_theme_state: Default::default(),
            game_mode_state: Default::default(),
            nav_pane_open,
        };
        this
    }

    fn update(&mut self, msg: MainMsg, ctx: &ComponentContext<Self>) {
        if self.snap.0.is_none() {
            // During startup, only navigation and refresh intent are accepted.
            // All write controls are absent from the loading view.
            if ctx.input().nav_seq != self.last_nav_seq {
                self.last_nav_seq = ctx.input().nav_seq;
                if let Some(page) = &ctx.input().start_page {
                    self.page = normalize_page(page);
                }
            }
            if ctx.input().refresh_seq != self.last_seq {
                self.last_seq = ctx.input().refresh_seq;
                self.request_bootstrap(ctx, true);
            }
            match msg {
                MainMsg::Navigate(Some(page)) => {
                    self.page = normalize_page(&page);
                    if self.page == "popup_blocker" {
                        self.on_enter_page(ctx);
                    }
                }
                MainMsg::NavigationSelected(Some(tag)) => {
                    if let Some(target) = selection_target(&self.page, &tag) {
                        self.page = target;
                        if self.page == "popup_blocker" || self.page == "security" {
                            self.on_enter_page(ctx);
                        }
                    }
                }
                MainMsg::ToggleNavPane => {
                    self.nav_pane_open = !self.nav_pane_open;
                    let _ = registry::write_hkcu_flag(
                        registry::H_SUPER_KEY,
                        "Ui.NavPaneOpen",
                        Some(self.nav_pane_open),
                    );
                }
                MainMsg::SetNavPaneOpen(open) => {
                    self.nav_pane_open = open;
                    let _ = registry::write_hkcu_flag(
                        registry::H_SUPER_KEY,
                        "Ui.NavPaneOpen",
                        Some(open),
                    );
                }
                MainMsg::PopupBlocker(pmsg) => {
                    let main_hwnd = MAIN_HWND.load(Ordering::SeqCst);
                    let (err, info) = self.popup_blocker_state.update(pmsg, main_hwnd, ctx);
                    if err.is_some() {
                        self.error = err;
                    }
                    if info.is_some() {
                        self.info = info;
                    }
                }
                MainMsg::PopupReloadDue => {
                    self.popup_reload_timer.take();
                    if self.page == "popup_blocker" && self.popup_detail_dirty {
                        self.reload_popup_detail();
                    }
                }
                MainMsg::Security(smsg) => {
                    let (err, info) =
                        self.security_state.update(smsg, self.page == "security", ctx);
                    if err.is_some() {
                        self.error = err;
                    }
                    if info.is_some() {
                        self.info = info;
                    }
                }
                MainMsg::ExternalRefresh => self.request_bootstrap(ctx, true),
                MainMsg::RetryBootstrap => {
                    self.sensor_timer.take();
                    self.request_bootstrap(ctx, false);
                }
                MainMsg::BootstrapSlow => { self.bootstrap_slow = true; }
                MainMsg::SnapshotReady(snapshot) => {
                    self.bootstrap_deadline = None;
                    let pending = self.snapshots.finish();
                    if !self.custom_charge_editing {
                        if let Some(ref p) = snapshot.charge.custom_profile {
                            self.custom_charge_start = p.start;
                            self.custom_charge_end = p.end;
                            self.custom_charge_name_draft = p.name.clone();
                        }
                    }
                    self.gpu_oc_draft.observe_applied(GpuOffsets {
                        core: snapshot.gpu_oc.core_offset_mhz,
                        memory: snapshot.gpu_oc.mem_offset_mhz,
                    });
                    self.snap.0 = Some(snapshot);
                    self.last_full_refresh = Instant::now();
                    self.on_enter_page(ctx);
                    self.sensor_timer = Some(ctx.set_timeout(Duration::from_secs(3), MainMsg::TickSensors));
                    if drivers::is_backup_running() {
                        self.backup_timer = Some(ctx.set_timeout(Duration::from_millis(200), MainMsg::TickBackup));
                    }
                    if pending { self.start_refresh_snapshot(ctx, RefreshKind::Full); }
                }
                _ => {}
            }
            return;
        }
        let prev_info = self.info.clone();
        let mut entered_page = false;
        if ctx.input().nav_seq != self.last_nav_seq {
            self.last_nav_seq = ctx.input().nav_seq;
            if let Some(p) = &ctx.input().start_page {
                entered_page = normalize_page(p) != self.page;
                self.navigate_to(p, ctx);
            }
        }
        let refresh_seq_changed = ctx.input().refresh_seq != self.last_seq;
        if refresh_seq_changed {
            self.last_seq = ctx.input().refresh_seq;
            if self.page == "auto_theme" && !entered_page {
                self.auto_theme_state.refresh(false);
            }
            if !entered_page || !refresh_on_page_entry(&self.page) {
                self.request_snapshot(ctx, false);
            }
            if !entered_page {
                self.invalidate_popup_views(ctx);
                if self.page == "security" {
                    self.security_state.window_shown(ctx);
                }
            }
        }

        match msg {
            MainMsg::ExternalRefresh => {
                crate::maintenance::autostart::invalidate_cache();
                crate::features::power_tuning::invalidate_state_cache();
                self.domain_refresh_gen = self.domain_refresh_gen.wrapping_add(1);
                if !refresh_seq_changed {
                    self.request_snapshot(ctx, false);
                }
                if self.page == "game_mode" {
                    self.game_mode_state.start_refresh(ctx);
                }
                if self.page == "auto_theme" || self.auto_theme_state.awaiting_location() {
                    self.auto_theme_state.refresh(false);
                }
                if !refresh_seq_changed {
                    self.invalidate_popup_views(ctx);
                }
            }
            MainMsg::SnapshotReady(mut s) => {
                self.domain_refresh_gen = self.domain_refresh_gen.wrapping_add(1);
                if self.snapshots.finish() {
                    // A change arrived during the read. Don't revert the user's selection.
                    self.start_refresh_snapshot(ctx, RefreshKind::Full);
                } else {
                    if self.gpu_oc_in_flight {
                        s.gpu_oc.core_offset_mhz = self.snap.gpu_oc.core_offset_mhz;
                        s.gpu_oc.mem_offset_mhz = self.snap.gpu_oc.mem_offset_mhz;
                    } else {
                        self.gpu_oc_draft.observe_applied(GpuOffsets {
                            core: s.gpu_oc.core_offset_mhz,
                            memory: s.gpu_oc.mem_offset_mhz,
                        });
                    }
                    if self.charge_writes_pending != 0 {
                        s.charge = self.snap.charge.clone();
                    }
                    if self.performance_writes_pending != 0 {
                        s.performance.honor_mode = self.snap.performance.honor_mode.clone();
                        s.performance.ac_preferred_mode = self.snap.performance.ac_preferred_mode.clone();
                        s.performance.hunter_gear = self.snap.performance.hunter_gear;
                    }
                    self.snap.0 = Some(s);
                }
            }
            MainMsg::DomainPatchReady { gen, patch } => {
                if gen != self.domain_refresh_gen {
                    return;
                }
                let saved_charge = (self.charge_writes_pending != 0).then(|| self.snap.charge.clone());
                let saved_perf = (self.performance_writes_pending != 0).then(|| {
                    (
                        self.snap.performance.honor_mode.clone(),
                        self.snap.performance.ac_preferred_mode.clone(),
                        self.snap.performance.hunter_gear,
                    )
                });
                let saved_gpu_oc = self
                    .gpu_oc_in_flight
                    .then_some((self.snap.gpu_oc.core_offset_mhz, self.snap.gpu_oc.mem_offset_mhz));
                let is_gpu_patch = matches!(patch, DomainPatch::Gpu { .. });
                self.snap.apply_domain_patch(patch);
                if let Some(c) = saved_charge {
                    self.snap.charge = c;
                }
                if let Some((hm, ac, gear)) = saved_perf {
                    self.snap.performance.honor_mode = hm;
                    self.snap.performance.ac_preferred_mode = ac;
                    self.snap.performance.hunter_gear = gear;
                }
                if let Some((core, mem)) = saved_gpu_oc {
                    self.snap.gpu_oc.core_offset_mhz = core;
                    self.snap.gpu_oc.mem_offset_mhz = mem;
                } else if is_gpu_patch {
                    self.gpu_oc_draft.observe_applied(GpuOffsets {
                        core: self.snap.gpu_oc.core_offset_mhz,
                        memory: self.snap.gpu_oc.mem_offset_mhz,
                    });
                }
            }
            MainMsg::TrayRestartDone(res) => {
                self.tray_restart_in_flight = false;
                match res {
                    Ok(status) => {
                        self.error = None;
                        self.info = Some(status);
                    }
                    Err(e) => {
                        self.info = None;
                        self.error = Some(e);
                    }
                }
            }
            MainMsg::BootstrapSlow | MainMsg::RetryBootstrap => {}
            MainMsg::TelemetryReady(s) => {
                if self.snapshots.finish() {
                    self.start_refresh_snapshot(ctx, RefreshKind::Full);
                } else {
                    self.snap.apply_live(s);
                }
            }
            MainMsg::Navigate(Some(tag)) => self.navigate_to(&tag, ctx),
            MainMsg::NavigationSelected(Some(tag)) => {
                // Programmatic selection sync (including a detail page's
                // parent) cannot navigate away from the actual content page.
                if let Some(target) = selection_target(&self.page, &tag) {
                    self.navigate_to(&target, ctx);
                }
            }
            MainMsg::ReturnToSecurity => {
                if self.page == "popup_blocker" {
                    self.navigate_to("security", ctx);
                    // The native reference is published after the next render.
                    // Return the focus to the button that opened the detail page.
                    self.security_focus_timer = Some(ctx.set_timeout(
                        Duration::from_millis(40), MainMsg::FocusSecurityRuleAction(0),
                    ));
                }
            }
            MainMsg::FocusSecurityRuleAction(attempt) => {
                self.security_focus_timer.take();
                if self.page == "security"
                    && !self.security_state.request_rule_focus()
                    && attempt < 3
                {
                    self.security_focus_timer = Some(ctx.set_timeout(
                        Duration::from_millis(40), MainMsg::FocusSecurityRuleAction(attempt + 1),
                    ));
                }
            }
            MainMsg::Navigate(None) | MainMsg::NavigationSelected(None) => {}
            MainMsg::TickSensors => {
                let is_fg = win32::is_app_foreground();
                if self.page == "security" {
                    self.security_state.foreground_changed(is_fg, ctx);
                }
                win32::set_efficiency_mode(!is_fg);
                let active_sensor_view = is_sensor_page(&self.page) && is_fg;
                let next_delay = if active_sensor_view {
                    self.request_snapshot(ctx, true);
                    Duration::from_secs(3)
                } else {
                    crate::hardware::gpu_load::release_gpu_pdh();
                    if !is_fg {
                        win32::trim_idle_memory();
                    }
                    Duration::from_secs(10)
                };
                self.sensor_timer = Some(ctx.set_timeout(next_delay, MainMsg::TickSensors));
            }
            MainMsg::KeepAwakeChoice(idx) => {
                match idx {
                    0 => keep_awake::stop(),
                    1 => {
                        keep_awake::stop();
                        let _ = keep_awake::start(Some(30));
                    }
                    2 => {
                        keep_awake::stop();
                        let _ = keep_awake::start(Some(60));
                    }
                    3 => {
                        keep_awake::stop();
                        let _ = keep_awake::start(Some(120));
                    }
                    4 => {
                        keep_awake::stop();
                        let _ = keep_awake::start(Some(240));
                    }
                    _ => {
                        keep_awake::stop();
                        let _ = keep_awake::start(None);
                    }
                }
                self.refresh(ctx);
            }
            MainMsg::ToggleKeepScreenOn(on) => {
                let _ = keep_awake::set_keep_screen_on(on);
                self.refresh(ctx);
            }
            MainMsg::ToggleKeepAppsActive(on) => {
                let _ = keep_awake::set_keep_apps_active(on);
                self.refresh(ctx);
            }
            MainMsg::ToggleRemoteMode(on) => {
                if on {
                    let _ = keep_awake::start_remote_mode();
                } else {
                    keep_awake::stop();
                }
                self.refresh(ctx);
            }
            MainMsg::ToggleLidAc(on) => {
                if let Err(e) = win32::set_lid_keep_running(false, on) {
                    self.error = Some(e);
                }
                self.refresh(ctx);
            }
            MainMsg::ToggleLidDc(on) => {
                if let Err(e) = win32::set_lid_keep_running(true, on) {
                    self.error = Some(e);
                }
                self.refresh(ctx);
            }
            MainMsg::ChargePreset(preset) => {
                // Only move the checkmark after hardware write succeeds (C05).
                self.enqueue_charge_write(ctx, move || {
                    let res = charge_limit::select_preset(preset);
                    MainMsg::ChargePresetDone { preset, res }
                });
            }
            MainMsg::ChargePresetDone { preset, res } => {
                self.charge_writes_pending = self.charge_writes_pending.saturating_sub(1);
                match res {
                    Ok(()) => {
                        self.snap.charge.selected_id = Some(preset.to_string());
                        self.snap.charge.current = Some(preset.to_string());
                        self.snap.charge.chosen = Some(preset.to_string());
                        self.snap.charge.once = false;
                        self.error = None;
                    }
                    Err(e) => {
                        self.error = Some(t(&e));
                    }
                }
                self.refresh(ctx);
            }
            MainMsg::ToggleChargeOnce(on) => {
                self.enqueue_charge_write(ctx, move || {
                    let plugged = win32::get_power_state().plugged_in;
                    MainMsg::ChargeOnceDone(charge_limit::set_charge_once(on, plugged))
                });
            }
            MainMsg::ChargeOnceDone(res) => {
                self.charge_writes_pending = self.charge_writes_pending.saturating_sub(1);
                if let Err(e) = res {
                    self.error = Some(t(&e));
                } else {
                    self.error = None;
                }
                self.refresh(ctx);
            }
            MainMsg::OpenBatteryReport => {
                if self.battery_report_loading {
                    return;
                }
                self.battery_report_loading = true;
                self.error = None;
                let done = ctx.completion();
                std::thread::spawn(move || {
                    let res = win32::open_battery_report();
                    let _ = done.complete(MainMsg::BatteryReportDone(res));
                });
            }
            MainMsg::BatteryReportDone(res) => {
                self.battery_report_loading = false;
                if let Err(e) = res {
                    self.error = Some(t(&e));
                }
            }
            MainMsg::KbLight(val) => {
                self.snap.keyboard.current = Some(val.to_string());
                self.run_priv_async("keyboard-light", val, ctx);
            }
            MainMsg::KbTimeout(val) => {
                if let Ok(secs) = val.parse::<u16>() {
                    self.snap.keyboard.idle_seconds = secs;
                }
                self.run_priv_async("keyboard-light-timeout", val, ctx);
            }
            MainMsg::KbAutoModeSelect(idx) => {
                let Some(mode) = idx.and_then(|i| KB_AUTO_MODE_OPTIONS.get(i).copied()) else {
                    return;
                };
                let cur = kb_auto_mode_from_flags(
                    self.snap.keyboard.theme_enabled,
                    self.snap.keyboard.schedule_enabled,
                );
                if mode == cur {
                    return;
                }
                match mode {
                    KbAutoMode::Off => {
                        schedule::set_enabled(false);
                        if let Err(e) = crate::features::keyboard_light::set_theme_enabled(false) {
                            self.error = Some(e);
                            self.kb_auto_revision = self.kb_auto_revision.wrapping_add(1);
                        } else {
                            self.snap.keyboard.theme_enabled = false;
                            self.snap.keyboard.schedule_enabled = false;
                        }
                        self.refresh(ctx);
                    }
                    KbAutoMode::FollowTheme => {
                        if let Err(e) = crate::features::keyboard_light::set_theme_enabled(true) {
                            self.error = Some(e);
                            self.kb_auto_revision = self.kb_auto_revision.wrapping_add(1);
                            self.refresh(ctx);
                        } else {
                            self.snap.keyboard.theme_enabled = true;
                            self.snap.keyboard.schedule_enabled = false;
                            let done = ctx.completion();
                            std::thread::spawn(move || {
                                let _ = crate::features::keyboard_light::reconcile_theme(true);
                                let _ = done.complete(MainMsg::PrivDone(Ok(())));
                            });
                        }
                    }
                    KbAutoMode::Schedule => {
                        schedule::set_enabled(true);
                        self.snap.keyboard.theme_enabled = false;
                        self.snap.keyboard.schedule_enabled = true;
                        let done = ctx.completion();
                        std::thread::spawn(move || {
                            let _ = schedule::tick();
                            let _ = done.complete(MainMsg::PrivDone(Ok(())));
                        });
                    }
                }
            }
            MainMsg::KbScheduleStart(Some(h)) => {
                let h = (h % 24) as u32;
                if self.snap.keyboard.schedule_start_hour % 24 == h {
                    return;
                }
                self.snap.keyboard.schedule_start_hour = h;
                schedule::set_start_hour(h);
                let done = ctx.completion();
                std::thread::spawn(move || {
                    let _ = schedule::tick();
                    let _ = done.complete(MainMsg::PrivDone(Ok(())));
                });
            }
            MainMsg::KbScheduleStart(None) => {}
            MainMsg::KbScheduleEnd(Some(h)) => {
                let h = (h % 24) as u32;
                if self.snap.keyboard.schedule_end_hour % 24 == h {
                    return;
                }
                self.snap.keyboard.schedule_end_hour = h;
                schedule::set_end_hour(h);
                let done = ctx.completion();
                std::thread::spawn(move || {
                    let _ = schedule::tick();
                    let _ = done.complete(MainMsg::PrivDone(Ok(())));
                });
            }
            MainMsg::KbScheduleEnd(None) => {}
            MainMsg::KbScheduleLevelIdx(idx) => {
                let Some(&lvl) = idx.and_then(|i| KB_SCHEDULE_LEVELS.get(i)) else {
                    return;
                };
                if self.snap.keyboard.schedule_level == lvl {
                    return;
                }
                self.snap.keyboard.schedule_level = lvl.to_string();
                schedule::set_level(lvl);
                let done = ctx.completion();
                std::thread::spawn(move || {
                    let _ = schedule::tick();
                    let _ = done.complete(MainMsg::PrivDone(Ok(())));
                });
            }
            MainMsg::KbThemeLight(Some(idx)) => {
                let lvl = crate::features::keyboard_light::THEME_LEVELS
                    .get(idx)
                    .copied()
                    .unwrap_or("Off");
                if self.snap.keyboard.theme_light_level == lvl {
                    return;
                }
                if let Err(e) = crate::features::keyboard_light::set_theme_light_level(lvl) {
                    self.error = Some(e);
                    self.refresh(ctx);
                } else {
                    self.snap.keyboard.theme_light_level = lvl.to_string();
                    let done = ctx.completion();
                    std::thread::spawn(move || {
                        let _ = crate::features::keyboard_light::reconcile_theme(true);
                        let _ = done.complete(MainMsg::PrivDone(Ok(())));
                    });
                }
            }
            MainMsg::KbThemeLight(None) => {}
            MainMsg::KbThemeDark(Some(idx)) => {
                let lvl = crate::features::keyboard_light::THEME_LEVELS
                    .get(idx)
                    .copied()
                    .unwrap_or("Dim");
                if self.snap.keyboard.theme_dark_level == lvl {
                    return;
                }
                if let Err(e) = crate::features::keyboard_light::set_theme_dark_level(lvl) {
                    self.error = Some(e);
                    self.refresh(ctx);
                } else {
                    self.snap.keyboard.theme_dark_level = lvl.to_string();
                    let done = ctx.completion();
                    std::thread::spawn(move || {
                        let _ = crate::features::keyboard_light::reconcile_theme(true);
                        let _ = done.complete(MainMsg::PrivDone(Ok(())));
                    });
                }
            }
            MainMsg::KbThemeDark(None) => {}
            MainMsg::FnMode(val) => {
                self.snap.hotkeys.fn_mode = Some(val.to_string());
                self.run_priv_async("fn-mode", val, ctx);
            }
            MainMsg::HotkeyComboSelect { key, idx } => {
                let Some(i) = idx else {
                    return;
                };
                let (cur_action, cur_cmd) = match key {
                    "F10" => (
                        self.snap.hotkeys.f10_action.as_str(),
                        self.snap.hotkeys.f10_command.clone(),
                    ),
                    "F11" => (
                        self.snap.hotkeys.f11_action.as_str(),
                        self.snap.hotkeys.f11_command.clone(),
                    ),
                    "F12" => (
                        self.snap.hotkeys.f12_action.as_str(),
                        self.snap.hotkeys.f12_command.clone(),
                    ),
                    _ => return,
                };
                if i == HOTKEY_IDS.len() {
                    if cur_action.eq_ignore_ascii_case("Custom") {
                        return;
                    }
                    if let Some(existing) = cur_cmd.filter(|s| !s.trim().is_empty()) {
                        if let Err(e) = hotkeys::set_hotkey(key, "Custom", Some(&existing)) {
                            self.error = Some(e);
                            if let Some(slot) = hotkey_key_slot(key) {
                                self.hotkey_revisions[slot] =
                                    self.hotkey_revisions[slot].wrapping_add(1);
                            }
                        } else {
                            match key {
                                "F10" => self.snap.hotkeys.f10_action = "Custom".to_string(),
                                "F11" => self.snap.hotkeys.f11_action = "Custom".to_string(),
                                "F12" => self.snap.hotkeys.f12_action = "Custom".to_string(),
                                _ => {}
                            }
                            self.refresh(ctx);
                        }
                    } else {
                        let title = t("Program to open");
                        let done = ctx.completion();
                        std::thread::spawn(move || {
                            let path = win32::pick_program_file(&title);
                            let _ = done.complete(MainMsg::HotkeyProgramPicked { key, path });
                        });
                    }
                } else if let Some(&(action, _)) = HOTKEY_IDS.get(i) {
                    if cur_action.eq_ignore_ascii_case(action) {
                        return;
                    }
                    if let Err(e) = hotkeys::set_hotkey(key, action, None) {
                        self.error = Some(e);
                        if let Some(slot) = hotkey_key_slot(key) {
                            self.hotkey_revisions[slot] =
                                self.hotkey_revisions[slot].wrapping_add(1);
                        }
                    } else {
                        match key {
                            "F10" => {
                                self.snap.hotkeys.f10_action = action.to_string();
                                self.snap.hotkeys.f10_command = None;
                            }
                            "F11" => {
                                self.snap.hotkeys.f11_action = action.to_string();
                                self.snap.hotkeys.f11_command = None;
                            }
                            "F12" => {
                                self.snap.hotkeys.f12_action = action.to_string();
                                self.snap.hotkeys.f12_command = None;
                            }
                            _ => {}
                        }
                        self.refresh(ctx);
                    }
                }
            }
            MainMsg::HotkeyChooseProgram(key) => {
                let title = t("Program to open");
                let done = ctx.completion();
                std::thread::spawn(move || {
                    let path = win32::pick_program_file(&title);
                    let _ = done.complete(MainMsg::HotkeyProgramPicked { key, path });
                });
            }
            MainMsg::HotkeyProgramPicked { key, path } => {
                if let Some(p) = path {
                    if let Err(e) = hotkeys::set_hotkey(key, "Custom", Some(&p)) {
                        self.error = Some(e);
                        if let Some(slot) = hotkey_key_slot(key) {
                            self.hotkey_revisions[slot] =
                                self.hotkey_revisions[slot].wrapping_add(1);
                        }
                    } else {
                        match key {
                            "F10" => {
                                self.snap.hotkeys.f10_action = "Custom".to_string();
                                self.snap.hotkeys.f10_command = Some(p);
                            }
                            "F11" => {
                                self.snap.hotkeys.f11_action = "Custom".to_string();
                                self.snap.hotkeys.f11_command = Some(p);
                            }
                            "F12" => {
                                self.snap.hotkeys.f12_action = "Custom".to_string();
                                self.snap.hotkeys.f12_command = Some(p);
                            }
                            _ => {}
                        }
                        self.refresh(ctx);
                    }
                } else if let Some(slot) = hotkey_key_slot(key) {
                    // File picker cancelled: restore the ComboBox visual selection to persisted action.
                    self.hotkey_revisions[slot] = self.hotkey_revisions[slot].wrapping_add(1);
                }
            }
            MainMsg::TouchpadVibration(v) => {
                if let Err(e) = touchpad::set_vibration(v) {
                    self.error = Some(e);
                } else {
                    self.refresh(ctx);
                }
            }
            MainMsg::TouchpadPress(v) => {
                if let Err(e) = touchpad::set_press(v) {
                    self.error = Some(e);
                } else {
                    self.refresh(ctx);
                }
            }
            MainMsg::TouchpadBrightnessEdge(on) => {
                if let Err(e) = touchpad::set_edge("brightness", on) {
                    self.error = Some(e);
                } else {
                    self.refresh(ctx);
                }
            }
            MainMsg::TouchpadVolumeEdge(on) => {
                if let Err(e) = touchpad::set_edge("volume", on) {
                    self.error = Some(e);
                } else {
                    self.refresh(ctx);
                }
            }
            MainMsg::TouchpadKnuckle(on) => {
                if let Err(e) = touchpad::set_knuckle_screenshot(on) {
                    self.error = Some(e);
                } else {
                    self.refresh(ctx);
                }
            }
            MainMsg::SetSpatialAudio(spatial) => {
                self.run_priv_async("spatial-audio", if spatial { "true" } else { "false" }, ctx);
            }
            MainMsg::DisplayRateHz(opt_hz) => {
                match opt_hz {
                    Some(hz) => {
                        let _ = display::set_auto_rate(false);
                        let _ = display::set_refresh_rate(hz);
                    }
                    None => {
                        let _ = display::set_auto_rate(true);
                    }
                }
                self.refresh(ctx);
            }
            MainMsg::ColorMode(mode) => {
                if let Err(e) = display::set_color_mode(mode) {
                    self.error = Some(e);
                } else {
                    self.refresh(ctx);
                }
            }
            MainMsg::ToggleNativeWhite(on) => {
                let _ = display::set_native_white(on);
                self.refresh(ctx);
            }
            MainMsg::PerfMode(val) => {
                self.performance_writes_pending = self.performance_writes_pending.saturating_add(1);
                self.snap.performance.honor_mode = val.to_string();
                self.snap.performance.ac_preferred_mode = val.to_string();
                self.error = None;
                self.performance_write_queue
                    .push_back(PerformanceWrite::Mode(val));
                self.start_next_performance_write(ctx);
            }
            MainMsg::PerfModeDone { mode, res } => {
                self.performance_write_active = false;
                self.performance_writes_pending = self.performance_writes_pending.saturating_sub(1);
                match res {
                    Ok(()) => {
                        self.error = None;
                        crate::features::hotkeys::show_perf_osd(mode);
                    }
                    Err(e) => {
                        let msg = t(&e);
                        osd_window::post_popup_sized(
                            osd_window::PopupIcon::PowerFail,
                            t("Power mode"),
                            Some(msg.clone()),
                            None,
                            Some(300.0),
                        );
                        self.error = Some(msg);
                        if mode == "Hunter" {
                            while matches!(
                                self.performance_write_queue.front(),
                                Some(PerformanceWrite::HunterGear(_))
                            ) {
                                self.performance_write_queue.pop_front();
                                self.performance_writes_pending =
                                    self.performance_writes_pending.saturating_sub(1);
                            }
                        }
                    }
                }
                self.refresh(ctx);
                self.start_next_performance_write(ctx);
            }
            MainMsg::TogglePerfRestoreOnAc(on) => {
                if let Err(e) = crate::features::performance_mode::set_restore_on_ac(on) {
                    self.error = Some(e);
                } else {
                    self.error = None;
                    self.refresh(ctx);
                }
            }
            MainMsg::WinPowerMode(val) => {
                if let Err(e) = crate::features::power_tuning::set_power_overlay_mode_guarded(val) {
                    self.error = Some(e);
                } else {
                    self.error = None;
                    self.refresh(ctx);
                }
            }
            MainMsg::GpuMode(mode) => {
                if self.gpu_switching {
                    return;
                }
                self.gpu_switching = true;
                self.error = None;
                self.info = None;
                let done = ctx.completion();
                win32::spawn_bg("md-ui-gpu-mode", move || {
                    let res = match privileged::run_action_detailed("gpu-mode", mode, true) {
                        Ok(privileged::PrivilegedOutcome::AppliedNeedsReboot) => Ok(true),
                        Ok(privileged::PrivilegedOutcome::Applied) => Ok(false),
                        Ok(privileged::PrivilegedOutcome::Unconfirmed) => {
                            Err("提权结果未确认，请刷新核对当前显卡模式".into())
                        }
                        Err(e) => Err(e),
                    };
                    let _ = done.complete(MainMsg::GpuModeDone(res));
                });
            }
            MainMsg::GpuModeDone(res) => {
                self.gpu_switching = false;
                match res {
                    Ok(needs_reboot) => {
                        if needs_reboot {
                            self.gpu_reboot_needed = true;
                            self.info = Some(t("Restart your laptop to apply the graphics mode."));
                        } else {
                            self.gpu_reboot_needed = false;
                        }
                        self.refresh(ctx);
                    }
                    Err(e) => self.error = Some(e),
                }
            }
            MainMsg::ToggleFanFull(on) => {
                self.snap.cooling.fan_full = on;
                self.run_priv_quiet("fan-full", if on { "true" } else { "false" }, ctx);
                osd_window::post_popup(
                    osd_window::PopupIcon::Info,
                    t(if on { "Turbo fan on" } else { "Turbo fan off" }),
                    None,
                    None,
                );
            }
            MainMsg::ToggleFanClean(on) => {
                self.snap.cooling.fan_clean_active = on;
                self.run_priv_quiet("fan-clean", if on { "true" } else { "false" }, ctx);
            }
            MainMsg::ToggleCustomCurve(on) => {
                self.snap.cooling.custom_curve_enabled = on;
                if on {
                    self.snap.cooling.fan_full = false;
                }
                self.run_priv_quiet("fan-custom", if on { "true" } else { "false" }, ctx);
            }
            MainMsg::FanPreset(preset) => {
                self.snap.cooling.curve_preset = preset.to_string();
                self.snap.cooling.custom_curve_enabled = true;
                self.snap.cooling.fan_full = false;
                self.snap.cooling.curve_cpu = match preset {
                    "quiet" => crate::features::cooling::QUIET_CURVE,
                    "cool" => crate::features::cooling::COOL_CURVE,
                    _ => crate::features::cooling::DEFAULT_CURVE,
                };
                self.run_priv_quiet("fan-preset", preset, ctx);
            }
            MainMsg::FanCurvePoint { idx, value } => {
                if idx < 10 {
                    let mut pts = self.snap.cooling.curve_cpu;
                    pts[idx] = value;
                    self.snap.cooling.curve_cpu = crate::features::cooling::sanitize_curve(pts);
                    self.snap.cooling.curve_preset = "custom".to_string();
                    let arg = format!("{idx}:{value}");
                    self.run_priv_quiet("fan-point", &arg, ctx);
                }
            }
            MainMsg::GpuOcDraft { core, mem } => {
                let c_mhz = core.clamp(
                    crate::features::gpu_oc::CORE_MIN_MHZ,
                    crate::features::gpu_oc::CORE_MAX_MHZ,
                );
                let m_mhz = mem.clamp(
                    crate::features::gpu_oc::MEM_MIN_MHZ,
                    crate::features::gpu_oc::MEM_MAX_MHZ,
                );
                self.gpu_oc_draft.edit(GpuOffsets {
                    core: c_mhz,
                    memory: m_mhz,
                });
                self.error = None;
            }
            MainMsg::GpuOcApply => {
                if self.gpu_oc_in_flight {
                    return;
                }
                let (c_mhz, m_mhz) = self
                    .gpu_oc_draft
                    .value()
                    .map(|g| (g.core, g.memory))
                    .unwrap_or((
                        self.snap.gpu_oc.core_offset_mhz,
                        self.snap.gpu_oc.mem_offset_mhz,
                    ));
                let c_mhz = c_mhz.clamp(
                    crate::features::gpu_oc::CORE_MIN_MHZ,
                    crate::features::gpu_oc::CORE_MAX_MHZ,
                );
                let m_mhz = m_mhz.clamp(
                    crate::features::gpu_oc::MEM_MIN_MHZ,
                    crate::features::gpu_oc::MEM_MAX_MHZ,
                );
                if self.snap.gpu_oc.apply_on_game_mode {
                    let (saved_c, saved_m) =
                        crate::features::gpu_oc::save_clock_offsets(c_mhz, m_mhz);
                    self.snap.gpu_oc.core_offset_mhz = saved_c;
                    self.snap.gpu_oc.mem_offset_mhz = saved_m;
                    self.gpu_oc_draft.observe_applied(GpuOffsets {
                        core: saved_c,
                        memory: saved_m,
                    });
                    self.gpu_oc_draft.discard();
                    self.error = None;
                    if crate::features::app_profiles::is_game_session_active() {
                        self.info = Some(format!(
                            "已保存游戏模式超频参数：核心 +{saved_c} MHz · 显存 +{saved_m} MHz（已交由后台托盘同步当前游戏会话并在退出时自动回滚）"
                        ));
                    } else {
                        self.info = Some(format!(
                            "已保存游戏模式超频参数：核心 +{saved_c} MHz · 显存 +{saved_m} MHz（进入游戏模式自动应用）"
                        ));
                    }
                    self.refresh(ctx);
                    return;
                }
                self.start_gpu_oc_worker(ctx, c_mhz, m_mhz);
            }
            MainMsg::GpuOcClocks { core, mem } => {
                if self.gpu_oc_in_flight {
                    return;
                }
                let c_mhz = core.clamp(
                    crate::features::gpu_oc::CORE_MIN_MHZ,
                    crate::features::gpu_oc::CORE_MAX_MHZ,
                );
                let m_mhz = mem.clamp(
                    crate::features::gpu_oc::MEM_MIN_MHZ,
                    crate::features::gpu_oc::MEM_MAX_MHZ,
                );
                if self.snap.gpu_oc.apply_on_game_mode {
                    let (saved_c, saved_m) =
                        crate::features::gpu_oc::save_clock_offsets(c_mhz, m_mhz);
                    self.snap.gpu_oc.core_offset_mhz = saved_c;
                    self.snap.gpu_oc.mem_offset_mhz = saved_m;
                    self.gpu_oc_draft.observe_applied(GpuOffsets {
                        core: saved_c,
                        memory: saved_m,
                    });
                    self.gpu_oc_draft.discard();
                    self.error = None;
                    if saved_c == 0 && saved_m == 0 {
                        self.info = Some("已重置游戏模式超频配置为默频（0 / 0 MHz）".into());
                    } else if crate::features::app_profiles::is_game_session_active() {
                        self.info = Some(format!(
                            "已保存游戏模式超频参数：核心 +{saved_c} MHz · 显存 +{saved_m} MHz（已交由后台托盘同步当前游戏会话）"
                        ));
                    } else {
                        self.info = Some(format!(
                            "已保存游戏模式超频参数：核心 +{saved_c} MHz · 显存 +{saved_m} MHz（进入游戏模式自动应用）"
                        ));
                    }
                    self.refresh(ctx);
                    return;
                }
                self.start_gpu_oc_worker(ctx, c_mhz, m_mhz);
            }
            MainMsg::GpuOcWorkerDone { applied, result } => {
                self.gpu_oc_in_flight = false;
                match result {
                    Ok(()) => {
                        self.snap.gpu_oc.core_offset_mhz = applied.0;
                        self.snap.gpu_oc.mem_offset_mhz = applied.1;
                        self.gpu_oc_draft.observe_applied(GpuOffsets {
                            core: applied.0,
                            memory: applied.1,
                        });
                        self.error = None;
                        self.info = Some(format!(
                            "已应用并保存超频：核心 +{} MHz · 显存 +{} MHz",
                            applied.0, applied.1
                        ));
                    }
                    Err(e) => {
                        self.error = Some(t(&e));
                        self.info = None;
                        self.snap.gpu_oc = crate::features::gpu_oc::read_state();
                        self.gpu_oc_draft.observe_applied(GpuOffsets {
                            core: self.snap.gpu_oc.core_offset_mhz,
                            memory: self.snap.gpu_oc.mem_offset_mhz,
                        });
                    }
                }
            }
            MainMsg::ToggleGpuOcBoot(on) => {
                if on == self.snap.gpu_oc.apply_on_boot {
                    return;
                }
                crate::features::gpu_oc::set_apply_on_boot(on);
                self.snap.gpu_oc.apply_on_boot = on;
                if on {
                    self.snap.gpu_oc.apply_on_game_mode = false;
                }
                self.refresh(ctx);
            }
            MainMsg::ToggleGpuOcGameMode(on) => {
                if on == self.snap.gpu_oc.apply_on_game_mode {
                    return;
                }
                crate::features::gpu_oc::set_apply_on_game_mode(on);
                self.snap.gpu_oc.apply_on_game_mode = on;
                if on {
                    self.snap.gpu_oc.apply_on_boot = false;
                    let in_game = crate::features::app_profiles::is_game_session_active();
                    if in_game {
                        self.info = Some(
                            "已开启游戏模式自动超频，已通知后台托盘同步当前游戏会话并在退出后回滚".into(),
                        );
                    } else {
                        self.info = Some(
                            "已开启游戏模式自动超频（进入游戏模式由托盘自动应用，退出自动恢复默频）".into(),
                        );
                    }
                } else {
                    let in_game = crate::features::app_profiles::is_game_session_active();
                    self.info = Some(if in_game {
                        "已关闭游戏模式自动超频，已通知后台托盘恢复当前游戏默频".into()
                    } else {
                        "已关闭游戏模式自动超频".into()
                    });
                }
                self.refresh(ctx);
            }
            MainMsg::GpuPowerLimits { tgp, temp, cpu } => {
                let tgp_c = tgp.clamp(
                    crate::features::gpu_oc::TGP_MIN_W,
                    crate::features::gpu_oc::TGP_MAX_W,
                );
                let temp_c = temp.clamp(
                    crate::features::gpu_oc::TEMP_MIN_C,
                    crate::features::gpu_oc::TEMP_MAX_C,
                );
                let cpu_c = cpu.clamp(
                    crate::features::gpu_oc::CPU_MIN_W,
                    crate::features::gpu_oc::CPU_MAX_W,
                );
                self.snap.gpu_oc.max_tgp_w = tgp_c;
                self.snap.gpu_oc.max_temp_c = temp_c;
                self.snap.gpu_oc.cpu_wattage_w = cpu_c;
                let arg = format!("{tgp_c},{temp_c},{cpu_c}");
                self.run_priv_quiet("gpu-power", &arg, ctx);
            }
            MainMsg::NvFpsLimit(fps) => {
                self.snap.gpu_oc.fps_limit = fps;
                let arg = fps.to_string();
                self.run_priv_quiet("nv-fps-limit", &arg, ctx);
            }
            MainMsg::NvPowerMode(mode) => {
                self.snap.gpu_oc.nv_power_mode = mode.to_string();
                self.run_priv_quiet("nv-power-mode", mode, ctx);
            }
            MainMsg::RebootNow => {
                if let Err(e) = win32::reboot_system() {
                    self.error = Some(e);
                }
            }
            MainMsg::CustomChargeStart(start) => {
                let s = start.clamp(30, 95);
                self.custom_charge_start = s;
                if self.custom_charge_end < s.saturating_add(5) {
                    self.custom_charge_end = s.saturating_add(5).min(100);
                }
            }
            MainMsg::CustomChargeEnd(end) => {
                let e = end.clamp(40, 100);
                self.custom_charge_end = e;
                if self.custom_charge_start > e.saturating_sub(5) {
                    self.custom_charge_start = e.saturating_sub(5).max(30);
                }
            }
            MainMsg::CustomChargePreset { start, end } => {
                if let Ok((s, e)) = charge_limit::validate_custom_range(start, end) {
                    self.custom_charge_start = s;
                    self.custom_charge_end = e;
                }
            }
            MainMsg::CustomChargeName(name) => {
                self.custom_charge_name_draft = name;
            }
            MainMsg::OpenCustomChargeEditor(edit_id) => {
                if let Some(ref id) = edit_id {
                    if let Some(p) = self
                        .snap
                        .charge
                        .custom_profiles
                        .iter()
                        .find(|p| &p.id == id)
                    {
                        self.custom_charge_name_draft = p.name.clone();
                        self.custom_charge_start = p.start;
                        self.custom_charge_end = p.end;
                        self.custom_charge_edit_id = Some(p.id.clone());
                    }
                } else {
                    self.custom_charge_name_draft.clear();
                    self.custom_charge_start = 50;
                    self.custom_charge_end = 80;
                    self.custom_charge_edit_id = None;
                }
                self.custom_charge_editing = true;
                self.error = None;
            }
            MainMsg::CancelCustomChargeEditor => {
                self.custom_charge_editing = false;
                self.custom_charge_edit_id = None;
            }
            MainMsg::SaveCustomCharge => {
                match charge_limit::upsert_custom_profile(
                    self.custom_charge_edit_id.as_deref(),
                    &self.custom_charge_name_draft,
                    self.custom_charge_start,
                    self.custom_charge_end,
                ) {
                    Ok(profile) => {
                        self.snap.charge.custom_start = profile.start;
                        self.snap.charge.custom_end = profile.end;
                        self.snap.charge.custom_profiles = charge_limit::list_custom_profiles();
                        self.snap.charge.custom_profile = Some(profile.clone());
                        self.custom_charge_editing = false;
                        self.custom_charge_edit_id = None;
                        self.error = None;
                        self.info = Some(format!(
                            "已保存充电方案「{}」({}%–{}%，未改变当前硬件阈值)",
                            profile.name, profile.start, profile.end
                        ));
                        self.refresh(ctx);
                    }
                    Err(e) => self.error = Some(e),
                }
            }
            MainMsg::SaveAndApplyCustomCharge | MainMsg::ApplyCustomCharge => {
                let profile = match charge_limit::upsert_custom_profile(
                    self.custom_charge_edit_id.as_deref(),
                    &self.custom_charge_name_draft,
                    self.custom_charge_start,
                    self.custom_charge_end,
                ) {
                    Ok(p) => p,
                    Err(e) => {
                        self.error = Some(e);
                        return;
                    }
                };
                self.snap.charge.custom_profiles = charge_limit::list_custom_profiles();
                self.snap.charge.custom_profile = Some(profile.clone());
                self.custom_charge_editing = false;
                self.custom_charge_edit_id = None;
                self.enqueue_charge_write(ctx, move || {
                    MainMsg::CustomChargeDone(charge_limit::apply_custom_profile(&profile).map(|_| {
                        format!("已启用「{}」({}%–{}%)", profile.name, profile.start, profile.end)
                    }))
                });
            }
            MainMsg::ApplySavedCustomCharge(id) => {
                let Some(profile) = self
                    .snap
                    .charge
                    .custom_profiles
                    .iter()
                    .find(|p| p.id == id)
                    .cloned()
                else {
                    return;
                };
                self.enqueue_charge_write(ctx, move || {
                    MainMsg::CustomChargeDone(charge_limit::apply_custom_profile(&profile).map(|_| {
                        format!("已启用「{}」({}%–{}%)", profile.name, profile.start, profile.end)
                    }))
                });
            }
            MainMsg::DeleteCustomCharge(id) => {
                self.enqueue_charge_write(ctx, move || {
                    let result = charge_limit::delete_custom_profile(&id);
                    MainMsg::CustomChargeDeleted(id, result)
                });
            }
            MainMsg::CustomChargeDeleted(id, result) => {
                self.charge_writes_pending = self.charge_writes_pending.saturating_sub(1);
                match result {
                    Ok(was_selected) => {
                        if self.custom_charge_edit_id.as_deref() == Some(id.as_str()) {
                            self.custom_charge_editing = false;
                            self.custom_charge_edit_id = None;
                        }
                        self.snap.charge.custom_profiles = charge_limit::list_custom_profiles();
                        self.snap.charge.custom_profile = self.snap.charge.custom_profiles.first().cloned();
                        self.error = None;
                        self.info = Some(if was_selected {
                            "已删除方案，并自动切回「家用 · 40–70%」".into()
                        } else {
                            "已删除自定义充电方案".into()
                        });
                    }
                    Err(e) => self.error = Some(t(&e)),
                }
                self.refresh(ctx);
            }
            MainMsg::CustomChargeDone(res) => {
                self.charge_writes_pending = self.charge_writes_pending.saturating_sub(1);
                match res {
                    Ok(msg) => {
                        self.error = None;
                        self.info = Some(msg);
                    }
                    Err(e) => self.error = Some(t(&e)),
                }
                self.refresh(ctx);
            }
            MainMsg::HunterGear(gear) => {
                let g = gear.clamp(1, 5);
                self.snap.performance.hunter_gear = g;
                self.performance_writes_pending = self.performance_writes_pending.saturating_add(1);
                self.error = None;
                self.performance_write_queue
                    .push_back(PerformanceWrite::HunterGear(g));
                self.start_next_performance_write(ctx);
            }
            MainMsg::HunterGearDone { gear, res } => {
                self.performance_write_active = false;
                self.performance_writes_pending = self.performance_writes_pending.saturating_sub(1);
                match res {
                    Ok(()) => {
                        self.error = None;
                        osd_window::post_popup_dots(
                            osd_window::PopupIcon::PowerHunter,
                            format!("狂战 {gear} 档"),
                            Some(
                                crate::features::performance_mode::hunter_gear_label(gear)
                                    .to_string(),
                            ),
                            (gear, 5),
                            None,
                        );
                    }
                    Err(e) => {
                        let msg = t(&e);
                        osd_window::post_popup_sized(
                            osd_window::PopupIcon::PowerFail,
                            t("Power mode"),
                            Some(msg.clone()),
                            None,
                            Some(300.0),
                        );
                        self.error = Some(msg);
                    }
                }
                self.refresh(ctx);
                self.start_next_performance_write(ctx);
            }
            MainMsg::SetRamTrimTier(tier) => {
                match crate::features::memory_trim::set_saved_tier(tier) {
                    Ok(t_val) => {
                        self.snap.app.ram_trim_tier = t_val;
                        self.error = None;
                        self.info = Some(format!(
                            "默认内存整理档位已设为第 {t_val} 档 · {}",
                            crate::features::memory_trim::tier_name(t_val)
                        ));
                        self.refresh(ctx);
                    }
                    Err(e) => self.error = Some(e),
                }
            }
            MainMsg::RunRamTrim(tier) => {
                if self.ram_trimming {
                    return;
                }
                self.ram_trimming = true;
                self.error = None;
                let done = ctx.completion();
                std::thread::spawn(move || {
                    let _ = crate::features::memory_trim::set_saved_tier(tier);
                    let res = crate::features::memory_trim::try_optimize_memory_with_exclusions(
                        tier,
                        win32::is_elevated(),
                        &[],
                    );
                    let _ = done.complete(MainMsg::RamTrimDone(res));
                });
            }
            MainMsg::RamTrimDone(res) => {
                self.ram_trimming = false;
                match res {
                    Ok(rep) => {
                        self.error = None;
                        use crate::features::memory_trim;
                        if self.snap.osd_enabled {
                            memory_trim::post_trim_osd(&rep);
                        } else {
                            self.info = Some(format!(
                                "{} · {}",
                                memory_trim::trim_result_title(&rep),
                                memory_trim::format_trim_osd_subtitle(&rep),
                            ));
                        }
                    }
                    Err(e) => {
                        if self.snap.osd_enabled && !win32::is_app_foreground() {
                            osd_window::post_popup_sized(
                                osd_window::PopupIcon::Warning,
                                "内存清理失败",
                                Some(e.clone()),
                                None,
                                Some(300.0),
                            );
                        }
                        self.error = Some(e);
                    }
                }
                self.refresh(ctx);
            }
            MainMsg::Cleaner(msg) => {
                let is_op_done = matches!(&msg, super::cleaner_page::CleanerMsg::OpDone(_));
                let notify_bg = self.page != "cleaner"
                    && matches!(
                        &msg,
                        super::cleaner_page::CleanerMsg::ScanDone(_)
                            | super::cleaner_page::CleanerMsg::OpDone(_)
                    );
                let (err, info) = self.cleaner_state.update(msg, ctx);
                if let Some(e) = err {
                    // On the cleaner page, OpDone errors already show inline in red inside the summary card.
                    if self.page != "cleaner" || !is_op_done {
                        self.error = Some(e);
                    }
                }
                if let Some(i) = info {
                    self.info = Some(i);
                } else if notify_bg {
                    self.info = Some(self.cleaner_state.completion_banner());
                }
            }
            MainMsg::PopupBlocker(msg) => {
                let main_hwnd = MAIN_HWND.load(Ordering::SeqCst);
                let summary_may_change = popup_summary_may_change(&msg);
                let (err, info) = self.popup_blocker_state.update(msg, main_hwnd, ctx);
                // Only persistence-affecting operations or explicit reloads
                // invalidate the overview, not typing, expanding or selecting.
                if summary_may_change {
                    self.security_state.invalidate_summary();
                    if self.page == "security" {
                        self.security_state.queue_summary_refresh(ctx);
                    }
                }
                if err.is_some() {
                    self.error = err;
                }
                if info.is_some() {
                    self.info = info;
                }
            }
            MainMsg::PopupReloadDue => {
                self.popup_reload_timer.take();
                if self.page == "popup_blocker" && self.popup_detail_dirty {
                    self.reload_popup_detail();
                }
            }
            MainMsg::Security(msg) => {
                let (err, info) = self.security_state.update(msg, self.page == "security", ctx);
                if err.is_some() {
                    self.error = err;
                }
                if info.is_some() {
                    self.info = info;
                }
            }
            MainMsg::AutoTheme(msg) => {
                self.auto_theme_state.update(msg, ctx);
            }
            MainMsg::GameMode(msg) => {
                let (err, info) = self.game_mode_state.update(msg, &mut self.snap, ctx);
                if err.is_some() {
                    self.error = err;
                }
                if info.is_some() {
                    self.info = info;
                }
            }
            MainMsg::LoadDrivers => self.start_drivers(ctx),
            MainMsg::DriversDone(res) => {
                self.drivers_loading = false;
                match res {
                    Ok(cat) => {
                        if cat.offering_code.is_none() {
                            self.error = Some(t("HONOR's server didn't respond. Try again later."));
                        }
                        self.driver_catalog = Some(cat);
                    }
                    Err(e) => self.error = Some(e),
                }
            }
            MainMsg::DownloadDriver { url, title } => {
                if self.driver_download_cancel.is_none() {
                    let cancel = Arc::new(AtomicBool::new(false));
                    self.driver_download_cancel = Some(cancel.clone());
                    let auto_scan = self.security_state.auto_scan_downloads();
                    self.error = None;
                    let done = ctx.completion();
                    self.driver_download_worker = Some(std::thread::spawn(move || {
                        let res = drivers::download_package_with_detection(&url, &title, &cancel, &auto_scan);
                        let _ = done.complete(MainMsg::DriverDownloadDone(res));
                    }));
                }
            }
            MainMsg::CancelDriverDownload => {
                if let Some(cancel) = &self.driver_download_cancel {
                    cancel.store(true, Ordering::Release);
                }
            }
            MainMsg::DriverDownloadDone(res) => {
                self.driver_download_cancel = None;
                self.driver_download_worker.take();
                match res {
                    Ok(outcome) => {
                        use drivers::DownloadStatus::*;
                        self.error = None;
                        let key = match outcome.status {
                            Opened => "Driver downloaded and opened: {0}",
                            OpenedAfterRuleCheck => "No loaded rule matched; driver opened: {0}",
                            SavedCancelled => "Saved without opening: cancelled · {0}",
                            SavedDeferred => "Saved without opening: rule check deferred · {0}",
                            SavedOptOut => "Saved without opening: rule check disabled during transfer · {0}",
                            SavedAlreadyAttempted => "Saved without opening: duplicate rule check · {0}",
                            SavedScanIncomplete => "Saved without opening: rule check incomplete · {0}",
                            SavedRuleMatch => "Saved without opening: rule matched · {0}",
                            SavedFileChanged => "Saved without opening: file changed · {0}",
                            SavedOpenFailed => "Saved but could not open: {0}",
                        };
                        let mut detail = tf(key, &[&outcome.path]);
                        if outcome.path.to_ascii_lowercase().ends_with(".zip") {
                            detail.push_str("\n");
                            detail.push_str(&t("ZIP: no Authenticode verification"));
                        }
                        self.info = Some(detail);
                    }
                    Err(e) if e.starts_with("Driver download canceled") => {
                        self.error = None;
                        self.info = Some(if e.contains("package saved at") { e } else { t("Download cancelled.") });
                    }
                    Err(e) => self.error = Some(e),
                }
            }
            MainMsg::BackupDrivers => {
                let dir = backup::app_backups_dir().join("Drivers");
                if drivers::start_backup_async(dir) {
                    self.backup_timer =
                        Some(ctx.set_timeout(Duration::from_millis(200), MainMsg::TickBackup));
                }
            }
            MainMsg::RestoreDrivers => {
                let title = t("Choose driver backup folder");
                let done = ctx.completion();
                std::thread::spawn(move || {
                    let picked = win32::pick_folder(&title);
                    let _ = done.complete(MainMsg::RestoreDriversPicked(picked));
                });
            }
            MainMsg::RestoreDriversPicked(Some(folder)) => {
                self.error = None;
                self.info = Some(t("Installing drivers…"));
                let done = ctx.completion();
                std::thread::spawn(move || {
                    let res = drivers::restore_drivers_from_dir(std::path::Path::new(&folder));
                    let _ = done.complete(MainMsg::RestoreDriversDone(res));
                });
            }
            MainMsg::RestoreDriversPicked(None) => {}
            MainMsg::RestoreDriversDone(res) => match res {
                Ok((count, reboot)) => {
                    let cs = count.to_string();
                    self.error = None;
                    self.info = Some(if reboot {
                        tf(
                            "{0} driver packages installed.\nRestart Windows to finish.",
                            &[&cs],
                        )
                    } else {
                        tf("{0} driver packages installed.", &[&cs])
                    });
                }
                Err(e) => {
                    self.info = None;
                    self.error = Some(e);
                }
            },
            MainMsg::TickBackup => {
                if drivers::is_backup_running() {
                    self.backup_timer =
                        Some(ctx.set_timeout(Duration::from_millis(200), MainMsg::TickBackup));
                } else {
                    self.backup_timer = None;
                }
            }
            MainMsg::OpenPath(path) => {
                let _ = win32::open_shell_target(&path);
            }
            MainMsg::ToggleTouchscreen(on) | MainMsg::ToggleCamera(on) => {
                let camera = matches!(msg, MainMsg::ToggleCamera(_));
                let done = ctx.completion();
                self.error = None;
                std::thread::spawn(move || {
                    use osd_window::PopupIcon;
                    let action = if camera { "camera-off" } else { "touchscreen-off" };
                    let res = privileged::run_action(action, if on { "false" } else { "true" }, true);
                    if res.is_ok() {
                        let (icon, title) = match (camera, on) {
                            (true, true) => (PopupIcon::Camera, "Camera on"),
                            (true, false) => (PopupIcon::CameraOff, "Camera off"),
                            (false, true) => (PopupIcon::Touchpad, "Touchscreen on"),
                            (false, false) => (PopupIcon::TouchpadOff, "Touchscreen off"),
                        };
                        osd_window::post_popup(icon, t(title), None, None);
                    }
                    let _ = done.complete(MainMsg::PrivDone(res));
                });
            }
            MainMsg::ToggleMic(on) => {
                match devices::set_mic_muted(!on) {
                    Ok(muted) => {
                        osd_window::post_popup(
                            if muted {
                                osd_window::PopupIcon::MicrophoneOff
                            } else {
                                osd_window::PopupIcon::Microphone
                            },
                            t(if muted { "Microphone off" } else { "Microphone on" }),
                            None,
                            None,
                        );
                    }
                    Err(e) => self.error = Some(e),
                }
                self.refresh(ctx);
            }
            MainMsg::LangSelect(val) => {
                let _ = registry::write_hkcu_string(
                    registry::H_SUPER_KEY,
                    "App.Language",
                    Some(val),
                );
                self.refresh(ctx);
            }
            MainMsg::ThemeSelect(idx) => {
                const THEME_OPTIONS: [&str; 3] = ["system", "light", "dark"];
                let Some(val) = idx.and_then(|i| THEME_OPTIONS.get(i).copied()) else {
                    return;
                };
                let cur = match self.snap.app.theme.as_str() {
                    "light" => "light",
                    "dark" => "dark",
                    _ => "system",
                };
                if cur != val {
                    match crate::state::write_appearance(val, &self.snap.app.backdrop) {
                        Ok((theme, _, _)) => self.snap.app.theme = theme,
                        Err(err) => {
                            self.error = Some(err);
                            self.theme_revision = self.theme_revision.wrapping_add(1);
                        }
                    }
                    self.refresh(ctx);
                }
            }
            MainMsg::BackdropSelect(val) => {
                if let Err(err) = crate::state::write_appearance(&self.snap.app.theme, val) {
                    self.error = Some(err);
                }
                self.refresh(ctx);
            }
            MainMsg::TrayMenuStyle(val) => {
                match crate::state::write_tray_menu_style(val) {
                    Ok(_) => {
                        self.error = None;
                        self.info = Some(
                            "托盘菜单风格已保存，点击右侧「立即重启托盘」可即刻生效".into(),
                        );
                    }
                    Err(e) => self.error = Some(e),
                }
                self.refresh(ctx);
            }
            MainMsg::RestartTrayDaemon => {
                if self.tray_restart_in_flight {
                    return;
                }
                self.error = None;
                self.info = Some("正在重启托盘进程…".into());
                let done = ctx.completion();
                self.tray_restart_in_flight = win32::spawn_bg("md-ui-restart-tray", move || {
                    use win32::TrayRestartOutcome::*;
                    let res = crate::reactor::request_tray_restart().map(|outcome| match outcome {
                        Replaced => "托盘进程已重启",
                        Started => "托盘进程已启动",
                        Recovered => "已恢复托盘，当前使用经典菜单。可再次重启以应用所选菜单风格",
                        Pending => "暂未确认托盘交接结果，请稍后检查托盘或重试",
                    }.into());
                    let _ = done.complete(MainMsg::TrayRestartDone(res));
                });
                if !self.tray_restart_in_flight {
                    self.info = None;
                    self.error = Some("无法启动托盘重启工作线程，请重试".into());
                }
            }
            MainMsg::ToggleTrayMiddleTrim(on) => {
                match crate::reactor::set_tray_middle_trim_enabled(on) {
                    Ok(()) => {
                        self.error = None;
                        self.refresh(ctx);
                    }
                    Err(e) => self.error = Some(e),
                }
            }
            MainMsg::OpenTrayCustomize(open) => {
                self.tray_customize_open = open;
            }
            MainMsg::ToggleTrayItem { id, visible } => {
                crate::ui::tray_menu::set_item_visible(id, visible);
                self.refresh(ctx);
            }
            MainMsg::SetTrayPlacement { id, placement } => {
                crate::ui::tray_menu::set_item_placement(id, placement);
                self.refresh(ctx);
            }
            MainMsg::ApplyCompactTrayLayout => {
                crate::ui::tray_menu::apply_compact_layout();
                self.info = Some("已应用精简托盘布局（保留未知旧项）".into());
                self.refresh(ctx);
            }
            MainMsg::DisableAllBackground => {
                let _ = crate::features::app_profiles::set_enabled(false);
                schedule::set_enabled(false);
                let _ = crate::features::keyboard_light::set_theme_enabled(false);
                let _ = crate::features::keyboard_light::set_off_on_lock(false);
                let _ = crate::features::keyboard_light::set_off_on_low_battery(false);
                let _ = crate::features::power_tuning::set_auto_saver(false, false, 0);
                let _ = display::set_auto_rate(false);
                let theme_result=crate::features::auto_theme::settings::disable_background();
                match theme_result{
                    Ok(())=>{self.error=None;self.info=Some(t("All background triggers disabled. Hardware settings stay manual."));}
                    Err(e)=>{self.info=None;self.error=Some(e);}
                }
                self.refresh(ctx);
            }
            MainMsg::ToggleKbOffOnLock(on) => {
                if let Err(e) = crate::features::keyboard_light::set_off_on_lock(on) {
                    self.error = Some(e);
                } else {
                    self.error = None;
                    self.refresh(ctx);
                }
            }
            MainMsg::ToggleKbOffOnLowBattery(on) => {
                if let Err(e) = crate::features::keyboard_light::set_off_on_low_battery(on) {
                    self.error = Some(e);
                } else {
                    self.error = None;
                    self.refresh(ctx);
                }
            }
            MainMsg::TogglePowerUnlock(on) => {
                let val = if on { "true" } else { "false" };
                self.run_priv_async("power-unlock", val, ctx);
            }
            MainMsg::IgpuMode(mode) => {
                if let Err(e) = crate::features::power_tuning::set_igpu_mode(mode) {
                    self.error = Some(e);
                } else {
                    self.error = None;
                    self.refresh(ctx);
                }
            }
            MainMsg::ToggleAdaptiveBrightness(on) => {
                if let Err(e) = crate::features::power_tuning::set_adaptive_brightness(on) {
                    self.error = Some(e);
                } else {
                    self.error = None;
                    self.refresh(ctx);
                }
            }
            MainMsg::ToggleDrr(on) => {
                if let Err(e) = display::set_drr_enabled(on) {
                    self.error = Some(e);
                } else {
                    self.error = None;
                    self.refresh(ctx);
                }
            }
            MainMsg::ShadowBoost(level) => {
                if let Err(e) = display::set_shadow_boost(level) {
                    self.error = Some(e);
                } else {
                    self.error = None;
                    self.refresh(ctx);
                }
            }
            MainMsg::PickIccProfile => {
                let title = t("Choose color profile (.icc / .icm)");
                let done = ctx.completion();
                std::thread::spawn(move || {
                    let path = win32::pick_icc_file(&title);
                    let _ = done.complete(MainMsg::IccProfilePicked(path));
                });
            }
            MainMsg::IccProfilePicked(path) => {
                if let Some(p) = path {
                    match display::apply_custom_icc_profile(&p) {
                        Ok(name) => {
                            self.error = None;
                            self.info = Some(tf("Color profile applied: {0}", &[&name]));
                            self.refresh(ctx);
                        }
                        Err(e) => self.error = Some(e),
                    }
                }
            }
            MainMsg::ResetIccProfile => {
                if let Err(e) = display::reset_custom_icc_profile() {
                    self.error = Some(e);
                } else {
                    self.error = None;
                    self.refresh(ctx);
                }
            }
            MainMsg::ToggleStartup(on) => {
                self.snap.app.autostart = on;
                self.run_priv_async("startup-enabled", if on { "true" } else { "false" }, ctx);
            }
            MainMsg::ToggleTouchpadEnabled(on) => {
                self.snap.touchpad_enabled = on;
                self.run_priv_async("touchpad-enabled", if on { "true" } else { "false" }, ctx);
                osd_window::post_popup(
                    if on {
                        osd_window::PopupIcon::Touchpad
                    } else {
                        osd_window::PopupIcon::TouchpadOff
                    },
                    t(if on { "Touchpad on" } else { "Touchpad off" }),
                    None,
                    None,
                );
            }
            MainMsg::ToggleTouchpadMouse(disable_with_mouse) => {
                match devices::set_touchpad_disable_with_mouse(disable_with_mouse) {
                    Ok(()) => {
                        self.snap.touchpad_disable_with_mouse = disable_with_mouse;
                        self.snap.touchpad_enabled = devices::is_touchpad_enabled();
                    }
                    Err(e) => self.error = Some(e),
                }
            }
            MainMsg::ToggleWifi(on) => {
                self.snap.wifi_enabled = Some(on);
                self.run_priv_async("wifi-enabled", if on { "true" } else { "false" }, ctx);
                osd_window::post_popup(
                    if on {
                        osd_window::PopupIcon::Wifi
                    } else {
                        osd_window::PopupIcon::WifiOff
                    },
                    if on { t("Wi-Fi on") } else { t("Wi-Fi off") },
                    None,
                    None,
                );
            }
            MainMsg::ToggleOsdEnabled(on) => {
                let _ = registry::write_hkcu_flag(
                    registry::H_SUPER_KEY,
                    "App.OsdEnabled",
                    Some(on),
                );
                self.snap.osd_enabled = on;
            }
            MainMsg::ToggleVbs(on) => {
                self.snap.vbs_enabled = on;
                self.run_priv_async("vbs-enabled", if on { "true" } else { "false" }, ctx);
                self.info = Some(t("Restart Windows for Core Isolation (VBS) changes to take effect."));
            }
            MainMsg::BackupSettings => {
                let title = t("Back up settings");
                let done = ctx.completion();
                std::thread::spawn(move || {
                    let path = win32::pick_save_settings_file(&title, "MagicDeck settings.txt");
                    let _ = done.complete(MainMsg::BackupSettingsPicked(path));
                });
            }
            MainMsg::BackupSettingsPicked(path_opt) => {
                if let Some(p) = path_opt {
                    match backup::export_to(std::path::Path::new(&p)) {
                        Ok(()) => self.info = Some(p),
                        Err(e) => self.error = Some(e),
                    }
                }
            }
            MainMsg::RestoreSettings => {
                let title = t("Restore settings");
                let done = ctx.completion();
                std::thread::spawn(move || {
                    let path = win32::pick_open_settings_file(&title);
                    let _ = done.complete(MainMsg::RestoreSettingsPicked(path));
                });
            }
            MainMsg::RestoreSettingsPicked(path_opt) => {
                if let Some(p) = path_opt {
                    match backup::import_from(std::path::Path::new(&p)) {
                        Ok(n) => {
                            self.info = Some(format!("{} ({n}). {}", t("Restore settings"),t("Restored automatic theme schedules need to be enabled again.")));
                            self.refresh(ctx);
                        }
                        Err(e) => self.error = Some(e),
                    }
                }
            }
            MainMsg::CopyDiagnostics => {
                let done = ctx.completion();
                std::thread::spawn(move || {
                    let _ = done.complete(MainMsg::DiagnosticsReady(build_diagnostics()));
                });
            }
            MainMsg::DiagnosticsReady(diag) => {
                if let Err(e) = win32::copy_text_to_clipboard(&diag) {
                    self.error = Some(e);
                } else {
                    self.info = Some(t("Copied"));
                }
            }
            MainMsg::ToggleUpdateCheck(on) => {
                let _ = registry::write_hkcu_flag(
                    registry::H_SUPER_KEY,
                    "App.UpdateCheck",
                    Some(on),
                );
                self.refresh(ctx);
            }
            MainMsg::CheckUpdates => {
                self.update_status = Some(t("Checking for updates…"));
                self.update_url = None;
                self.error = None;
                let done = ctx.completion();
                std::thread::spawn(move || {
                    let res = crate::maintenance::updater::check_latest_release();
                    let _ = done.complete(MainMsg::UpdatesDone(res));
                });
            }
            MainMsg::UpdatesDone(res) => match res {
                Ok(info) => {
                    if info.is_newer {
                        self.update_status = Some(tf("Version {0} is out", &[&info.latest_tag]));
                        self.update_url = Some(info.release_url);
                    } else {
                        self.update_status = Some(t("Up to date"));
                        self.update_url = None;
                    }
                }
                Err(e) => {
                    self.update_status = Some(t("The update check didn't finish"));
                    self.update_url = None;
                    self.error = Some(e);
                }
            },
            MainMsg::OpenUpdateRelease => {
                if let Some(url) = &self.update_url {
                    crate::maintenance::updater::open_url(url);
                }
            }
            MainMsg::InstallUpdateNow => {
                if !self.update_installing {
                    self.update_installing = true;
                    self.error = None;
                    self.info = Some(t("Downloading and verifying update…"));
                    let done = ctx.completion();
                    std::thread::spawn(move || {
                        let res = crate::maintenance::updater::download_and_apply_update();
                        let _ = done.complete(MainMsg::InstallUpdateDone(res));
                    });
                }
            }
            MainMsg::InstallUpdateDone(res) => {
                self.update_installing = false;
                match res {
                    Ok(tag) => {
                        self.error = None;
                        self.info = Some(tf("Installer launched for {0}.", &[&tag]));
                    }
                    Err(e) => {
                        self.info = None;
                        self.error = Some(e);
                    }
                }
            }
            MainMsg::ToggleChargeTurbo(on) => {
                let val = if on { "true" } else { "false" };
                self.run_priv_async("charge-turbo", val, ctx);
            }
            MainMsg::ToggleLidPowerOn(on) => {
                let val = if on { "true" } else { "false" };
                self.run_priv_async("lid-power-on", val, ctx);
            }
            MainMsg::RebootToUefi => {
                self.run_priv_async("reboot-uefi", "true", ctx);
            }
            MainMsg::ResetGpuDriver => {
                if let Err(e) = win32::reset_gpu_driver() {
                    self.error = Some(e);
                } else {
                    self.info = Some(t("Graphics driver reset triggered (Win+Ctrl+Shift+B)."));
                }
            }
            MainMsg::CpuTurboMode(mode) => {
                if let Err(e) = crate::features::power_tuning::set_turbo_mode(mode) {
                    self.error = Some(e);
                } else {
                    self.error = None;
                    self.refresh(ctx);
                }
            }
            MainMsg::SleepHibernateDc(secs) => {
                if let Err(e) = crate::features::power_tuning::set_sleep_hibernate_dc_secs(secs) {
                    self.error = Some(e);
                } else {
                    self.error = None;
                    self.refresh(ctx);
                }
            }
            MainMsg::SleepHibernateDcIdx(opt) => {
                if let Some(idx) = opt {
                    let secs = match idx {
                        1 => 1800,
                        2 => 3600,
                        3 => 7200,
                        _ => 0,
                    };
                    if secs == self.snap.power_tuning.sleep_hibernate_dc_secs {
                        return;
                    }
                    if let Err(e) =
                        crate::features::power_tuning::set_sleep_hibernate_dc_secs(secs)
                    {
                        self.error = Some(e);
                    } else {
                        self.error = None;
                        self.refresh(ctx);
                    }
                }
            }
            MainMsg::BatterySaverThreshold(pct) => {
                if let Err(e) = crate::features::power_tuning::set_battery_saver_threshold(pct) {
                    self.error = Some(e);
                } else {
                    self.error = None;
                    self.refresh(ctx);
                }
            }
            MainMsg::BatterySaverThresholdIdx(opt) => {
                if let Some(idx) = opt {
                    let pct = match idx {
                        1 => 20,
                        2 => 30,
                        3 => 100,
                        _ => 0,
                    };
                    if pct == self.snap.power_tuning.battery_saver_threshold {
                        return;
                    }
                    if let Err(e) =
                        crate::features::power_tuning::set_battery_saver_threshold(pct)
                    {
                        self.error = Some(e);
                    } else {
                        self.error = None;
                        self.refresh(ctx);
                    }
                }
            }
            MainMsg::ToggleAutoSaver(on) => {
                let pt = &self.snap.power_tuning;
                if let Err(e) = crate::features::power_tuning::set_auto_saver(
                    on,
                    pt.auto_saver_disable_turbo,
                    pt.auto_saver_dim_delta,
                ) {
                    self.error = Some(e);
                } else {
                    self.error = None;
                    self.refresh(ctx);
                }
            }
            MainMsg::ToggleAutoSaverTurbo(on) => {
                let pt = &self.snap.power_tuning;
                if let Err(e) = crate::features::power_tuning::set_auto_saver(
                    pt.auto_saver_enabled,
                    on,
                    pt.auto_saver_dim_delta,
                ) {
                    self.error = Some(e);
                } else {
                    self.error = None;
                    self.refresh(ctx);
                }
            }
            MainMsg::AutoSaverDimDelta(delta) => {
                let pt = &self.snap.power_tuning;
                if let Err(e) = crate::features::power_tuning::set_auto_saver(
                    pt.auto_saver_enabled,
                    pt.auto_saver_disable_turbo,
                    delta,
                ) {
                    self.error = Some(e);
                } else {
                    self.error = None;
                    self.refresh(ctx);
                }
            }
            MainMsg::AutoSaverDimDeltaIdx(opt) => {
                if let Some(idx) = opt {
                    let delta = match idx {
                        1 => 15,
                        2 => 20,
                        3 => 30,
                        _ => 0,
                    };
                    let pt = &self.snap.power_tuning;
                    if delta == pt.auto_saver_dim_delta {
                        return;
                    }
                    if let Err(e) = crate::features::power_tuning::set_auto_saver(
                        pt.auto_saver_enabled,
                        pt.auto_saver_disable_turbo,
                        delta,
                    ) {
                        self.error = Some(e);
                    } else {
                        self.error = None;
                        self.refresh(ctx);
                    }
                }
            }
            MainMsg::ToggleExternalOnly(on) => {
                if let Err(e) = display::set_external_only(on) {
                    self.error = Some(e);
                } else {
                    self.error = None;
                    self.refresh(ctx);
                }
            }
            MainMsg::ShowBlackCurtain => {
                if crate::reactor::is_window_only_mode()
                    && win32::is_single_instance_running("Local\\MagicDeckSingleInstance")
                {
                    let _ = win32::signal_show_event("Local\\MagicDeckBlackCurtain");
                } else {
                    display::show_black_curtain();
                }
            }
            MainMsg::ToggleAppProfiles(on) => {
                if let Err(e) = crate::features::app_profiles::set_enabled(on) {
                    self.error = Some(e);
                } else {
                    self.error = None;
                    self.refresh(ctx);
                }
            }
            MainMsg::AddAppProfile => {
                let title = t("Choose a game or app (.exe)");
                let done = ctx.completion();
                std::thread::spawn(move || {
                    let path = win32::pick_program_file(&title);
                    let _ = done.complete(MainMsg::AppProfilePicked(path));
                });
            }
            MainMsg::AppProfilePicked(path) => {
                if let Some(p) = path {
                    let highest_hz = self.snap.display.info.as_ref().map(|i| i.highest_hz);
                    let rule = crate::features::app_profiles::make_default_rule(
                        p,
                        crate::features::app_profiles::ProcessPolicy::Game,
                        None,
                        highest_hz,
                    );
                    if let Err(e) = crate::features::app_profiles::upsert_rule(rule) {
                        self.error = Some(e);
                    } else {
                        self.error = None;
                        self.refresh(ctx);
                    }
                }
            }
            MainMsg::RemoveAppProfile(exe) => {
                if let Err(e) = crate::features::app_profiles::remove_rule(&exe) {
                    self.error = Some(e);
                } else {
                    self.error = None;
                    self.refresh(ctx);
                }
            }
            MainMsg::PcManagerCompatMode(mode) if mode != "full" => {
                if self.oem_osd_busy {
                    return;
                }
                match crate::features::pc_manager_compat::set_mode(mode) {
                    Ok(mode) => {
                        self.snap.pc_manager_compat.mode = mode;
                        self.error = None;
                        self.info = None;
                        self.refresh(ctx);
                    }
                    Err(err) => self.error = Some(err),
                }
            }
            MainMsg::PcManagerCompatMode(_) | MainMsg::TakeoverOemOsd => {
                if !self.oem_osd_busy {
                    self.oem_osd_busy = true;
                    self.error = None;
                    self.info = Some("正在停用官方 OSD、管家与自动更新服务…".into());
                    let done = ctx.completion();
                    std::thread::spawn(move || {
                        let res = if win32::is_elevated() {
                            crate::maintenance::installer::take_over_oem_osd()
                                .map(|_| "已停用官方 OSD、管家与自动更新服务并完成接管。".to_string())
                        } else {
                            win32::run_elevated_self("--takeover-oem").and_then(|c| {
                                if c == 0 {
                                    Ok("已停用官方 OSD、管家与自动更新服务并完成接管。".to_string())
                                } else {
                                    Err(format!("提权接管失败 (退出码 {c})"))
                                }
                            })
                        };
                        let _ = done.complete(MainMsg::OemOsdDone(res));
                    });
                }
            }
            MainMsg::RestoreOemOsd => {
                if !self.oem_osd_busy {
                    self.oem_osd_busy = true;
                    self.error = None;
                    self.info = Some("正在恢复官方 OSD 与管家服务…".into());
                    let done = ctx.completion();
                    std::thread::spawn(move || {
                        let res = if win32::is_elevated() {
                            crate::maintenance::installer::restore_oem_osd()
                                .map(|_| "已恢复官方 OSD 与管家服务。".to_string())
                        } else {
                            win32::run_elevated_self("--restore-oem").and_then(|c| {
                                if c == 0 {
                                    Ok("已恢复官方 OSD 与管家服务。".to_string())
                                } else {
                                    Err(format!("官方组件恢复未完成，已保留恢复记录。请检查安装日志并使用原接管账户重试（退出码 {c}）"))
                                }
                            })
                        };
                        let _ = done.complete(MainMsg::OemOsdDone(res));
                    });
                }
            }
            MainMsg::OemOsdDone(res) => {
                self.oem_osd_busy = false;
                self.info = None;
                match res {
                    Ok(msg) => {
                        self.error = None;
                        self.info = Some(msg);
                    }
                    Err(e) => {
                        self.error = Some(e);
                    }
                }
                self.refresh(ctx);
            }
            MainMsg::RunFanDiagnostics => {
                if !self.fan_diag_loading {
                    self.fan_diag_loading = true;
                    let done = ctx.completion();
                    std::thread::spawn(move || {
                        let rep = crate::features::fan_diagnostics::run_diagnostics();
                        let _ = done.complete(MainMsg::FanDiagnosticsDone(rep));
                    });
                }
            }
            MainMsg::FanDiagnosticsDone(rep) => {
                self.fan_diag_loading = false;
                self.fan_diag_report = Some(rep);
            }
            MainMsg::ApplyFanDiagFix(fix_id) => {
                if let Err(e) = crate::features::fan_diagnostics::apply_fix(&fix_id) {
                    self.error = Some(e);
                } else {
                    self.error = None;
                    self.info = Some(t("Fix applied."));
                    let done = ctx.completion();
                    std::thread::spawn(move || {
                        let rep = crate::features::fan_diagnostics::run_diagnostics();
                        let _ = done.complete(MainMsg::FanDiagnosticsDone(rep));
                    });
                    self.refresh(ctx);
                }
            }
            MainMsg::PrivDone(res) => {
                match res {
                    Ok(()) => self.error = None,
                    Err(e) => self.error = Some(t(&e)),
                }
                self.refresh(ctx);
            }
            MainMsg::PrivDoneQuiet(res) => {
                match res {
                    Ok(()) => self.error = None,
                    Err(e) => self.error = Some(t(&e)),
                }
                ctx.input().on_refresh.call(());
            }
            MainMsg::OpenUninstall => ctx.input().on_open_uninstall.call(()),
            MainMsg::ToggleNavPane => {
                self.nav_pane_open = !self.nav_pane_open;
                let _ = registry::write_hkcu_flag(
                    registry::H_SUPER_KEY,
                    "Ui.NavPaneOpen",
                    Some(self.nav_pane_open),
                );
            }
            MainMsg::SetNavPaneOpen(open) => {
                if self.nav_pane_open != open {
                    self.nav_pane_open = open;
                    let _ = registry::write_hkcu_flag(
                        registry::H_SUPER_KEY,
                        "Ui.NavPaneOpen",
                        Some(open),
                    );
                }
            }
            MainMsg::DismissError => {
                self.error = None;
            }
            MainMsg::DismissInfo => {
                self.info = None;
                self.toast_timer = None;
            }
            MainMsg::AutoDismissInfo(seq) => {
                if seq == self.toast_seq {
                    self.info = None;
                    self.toast_timer = None;
                }
            }
        }
        let notice = self.auto_theme_state.take_notice();
        let restart_info_timer = notice.is_some();
        if let Some((severity, message)) = notice {
            self.info = Some(message);
            self.info_severity = severity;
        } else if self.info != prev_info {
            self.info_severity = InfoBarSeverity::Informational;
        }
        if restart_info_timer || self.info != prev_info {
            if self.info.is_some() {
                self.toast_seq = self.toast_seq.wrapping_add(1);
                let seq = self.toast_seq;
                self.toast_timer = Some(ctx.set_timeout(
                    Duration::from_millis(3500),
                    MainMsg::AutoDismissInfo(seq),
                ));
            } else {
                self.toast_timer = None;
            }
        }
    }

    fn view(&self, input: &MainInput, ctx: &mut ViewContext<Self>) -> View {
        let (_, backdrop, dark) = read_appearance();
        let colors = UiColors::for_mode(dark);

        ctx.window_title("MagicDeck");
        ctx.window_visuals(
            WindowVisuals::new()
                .icon(input.icon_path.to_string_lossy().as_ref())
                .backdrop(match backdrop.as_str() {
                    "acrylic" => SystemBackdrop::Acrylic,
                    "none" => SystemBackdrop::None,
                    _ => SystemBackdrop::Mica,
                })
                .theme(if dark {
                    WindowTheme::Dark
                } else {
                    WindowTheme::Light
                })
                .initial_placement(crate::ui::osd_window::centered_placement(1040.0, 740.0).into())
                .constraints(WindowConstraints {
                    min_width: Some(720.0),
                    min_height: Some(500.0),
                    ..Default::default()
                }),
        );

        if self.snap.0.is_none() {
            // Keep navigation and non-hardware tool pages interactive even while hardware queries run (U01).
            let loading_nav = vec![
                ("home", "主页概览".into(), "\u{E80F}"),
                ("security", t("Security Center"), "\u{EA18}"),
                ("popup_blocker", t("Popup blocker"), "\u{F140}"),
            ];
            let mut menu_views = Vec::new();
            for (id, label, glyph) in &loading_nav {
                menu_views.push(keyed(
                    *id,
                    NavigationViewItem::new()
                        .tag(*id)
                        .content(label.clone())
                        .icon(Icon::font(*glyph))
                        .is_selected(nav_parent(&self.page) == *id),
                ));
            }
            let page_body: View = if self.page == "popup_blocker" {
                let mut children: Vec<View> = vec![TextBlock::new()
                    .text(t("Popup blocker"))
                    .font_size(28.0)
                    .font_weight(FontWeight::SEMI_BOLD)
                    .into()];
                children.extend(self.popup_blocker_state.render(ctx, colors));
                ScrollViewer::new()
                    .content(
                        Border::new()
                            .padding(Thickness::new(24.0, 16.0, 24.0, 24.0))
                            .content(StackPanel::new().spacing(12.0).children(children)),
                    )
                    .into()
            } else if self.page == "security" {
                let mut children: Vec<View> = vec![TextBlock::new()
                    .text(t("Security Center"))
                    .font_size(28.0)
                    .font_weight(FontWeight::SEMI_BOLD)
                    .into()];
                children.extend(self.security_state.render(ctx, colors));
                ScrollViewer::new()
                    .content(
                        Border::new()
                            .padding(Thickness::new(24.0, 16.0, 24.0, 24.0))
                            .content(StackPanel::new().spacing(12.0).children(children)),
                    )
                    .into()
            } else {
                StackPanel::new()
                    .spacing(16.0)
                    .horizontal_alignment(HorizontalAlignment::Center)
                    .vertical_alignment(VerticalAlignment::Center)
                    .children((
                        ProgressRing::new().is_active(true).is_indeterminate(true).width(32.0).height(32.0),
                        TextBlock::new()
                            .text(t(if self.bootstrap_slow {
                                "Device status is taking longer than expected. You can close this window."
                            } else {
                                "Loading device status…"
                            }))
                            .font_size(16.0)
                            .text_wrapping(TextWrapping::Wrap)
                            .max_width(400.0),
                    ))
                    .into()
            };
            let title_icon: View = match Image::new().source_file(&input.logo_path) {
                Ok(img) => img
                    .width(18.0)
                    .height(18.0)
                    .vertical_alignment(VerticalAlignment::Center)
                    .into(),
                Err(_) => FontIcon::new()
                    .glyph("\u{E7F8}")
                    .font_size(14.0)
                    .vertical_alignment(VerticalAlignment::Center)
                    .into(),
            };
            let title_header = StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(8.0)
                .margin(Thickness::new(4.0, 0.0, 8.0, 0.0))
                .vertical_alignment(VerticalAlignment::Center)
                .children((
                    title_icon,
                    TextBlock::new()
                        .text("MagicDeck")
                        .font_size(12.5)
                        .font_weight(FontWeight::SEMI_BOLD)
                        .vertical_alignment(VerticalAlignment::Center),
                    TextBlock::new()
                        .text(crate::maintenance::version::tag())
                        .font_size(11.0)
                        .foreground(colors.tertiary)
                        .vertical_alignment(VerticalAlignment::Center),
                ));
            let nav = NavigationView::new()
                .pane_display_mode(NavigationViewPaneDisplayMode::Left)
                .is_settings_visible(false)
                .is_back_button_visible(NavigationViewBackButtonVisible::Collapsed)
                .is_pane_toggle_button_visible(false)
                .is_pane_open(self.nav_pane_open)
                .open_pane_length(228.0)
                .on_is_pane_open_changed(ctx.callback(|open: bool| MainMsg::SetNavPaneOpen(open)))
                .keyed_menu_items(menu_views)
                .on_selected_tag_changed(
                    ctx.callback(|tag: Option<Rc<str>>| MainMsg::NavigationSelected(tag.map(|s| s.to_string()))),
                )
                .content(page_body)
                .grid_row(1);
            let title_bar = TitleBar::new()
                .preferred_height(WindowTitleBarHeight::Standard)
                .is_back_button_visible(false)
                .is_pane_toggle_button_visible(true)
                .on_pane_toggle_requested(ctx.message(MainMsg::ToggleNavPane))
                .left_header(title_header)
                .horizontal_alignment(HorizontalAlignment::Stretch)
                .grid_row(0);
            return Grid::new()
                .rows([GridLength::Auto, GridLength::Star(1.0)])
                .children((title_bar, nav))
                .into();
        }

        let nav_items = build_nav_items(&self.snap);
        let page_title = if self.page == "system" {
            t("Settings")
        } else if self.page == "popup_blocker" {
            t("Popup blocker")
        } else {
            nav_items
                .iter()
                .find(|(id, _, _)| *id == self.page)
                .map(|(_, label, _)| label.clone())
                .unwrap_or_else(|| t("Home§page"))
        };

        let mut menu_views = Vec::new();
        for (id, label, glyph) in nav_items {
            menu_views.push(keyed(
                id,
                NavigationViewItem::new()
                    .tag(id)
                    .content(label)
                    .icon(Icon::font(glyph))
                    .is_selected(nav_parent(&self.page) == id),
            ));
        }
        let footer_views = vec![keyed(
            "system",
            NavigationViewItem::new()
                .tag("system")
                .content(t("Settings"))
                .icon(Icon::font("\u{E713}"))
                .is_selected(self.page == "system"),
        )];

        let mut page_children: Vec<View> = Vec::new();
        if self.page == "popup_blocker" {
            page_children.push(
                TextBlock::new().text(page_title).font_size(28.0)
                    .font_weight(FontWeight::SEMI_BOLD).into(),
            );
            if let Some(desc) = page_description(&self.page) {
                page_children.push(
                    TextBlock::new().text(desc).font_size(14.0)
                        .foreground(colors.secondary)
                        .text_wrapping(TextWrapping::Wrap).into(),
                );
            }
        } else if self.page == "system" && self.tray_customize_open {
            page_children.push(
                StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(6.0)
                    .vertical_alignment(VerticalAlignment::Center)
                    .children((
                        Border::new()
                            .pointer_cursor(InputSystemCursorShape::Hand)
                            .vertical_alignment(VerticalAlignment::Center)
                            .content(
                                Button::new()
                                    .style(ButtonStyle::Subtle)
                                    .padding(Thickness::new(4.0, 0.0, 4.0, 2.0))
                                    .content(
                                        TextBlock::new()
                                            .text(page_title)
                                            .font_size(28.0)
                                            .font_weight(FontWeight::SEMI_BOLD)
                                            .foreground(colors.secondary),
                                    )
                                    .on_click(ctx.message(MainMsg::OpenTrayCustomize(false))),
                            ),
                        FontIcon::new()
                            .glyph("\u{E76C}")
                            .font_size(14.0)
                            .foreground(colors.tertiary)
                            .vertical_alignment(VerticalAlignment::Center),
                        TextBlock::new()
                            .text(t("Tray menu"))
                            .font_size(28.0)
                            .font_weight(FontWeight::SEMI_BOLD)
                            .vertical_alignment(VerticalAlignment::Center),
                    ))
                    .into(),
            );
            page_children.push(
                TextBlock::new()
                    .text(t("Choose which items appear in the tray context menu."))
                    .font_size(14.0)
                    .foreground(colors.secondary)
                    .text_wrapping(TextWrapping::Wrap)
                    .into(),
            );
        } else {
            page_children.push(
                TextBlock::new()
                    .text(page_title)
                    .font_size(28.0)
                    .font_weight(FontWeight::SEMI_BOLD)
                    .into(),
            );
            if let Some(desc) = page_description(&self.page) {
                page_children.push(
                    TextBlock::new()
                        .text(desc)
                        .font_size(14.0)
                        .foreground(colors.secondary)
                        .text_wrapping(TextWrapping::Wrap)
                        .into(),
                );
            }
        }
        page_children.extend(self.render_page(ctx, colors));

        let scroll = ScrollViewer::new().content(
            Border::new()
                .padding(Thickness::new(24.0, 18.0, 24.0, 24.0))
                .content(StackPanel::new().spacing(14.0).children(page_children)),
        );

        let toast_card = |bar: InfoBar| -> View {
            Border::new()
                .background(Brush::Theme(ThemeBrush::SolidBackground))
                .border_brush(Brush::Theme(ThemeBrush::CardStroke))
                .border_thickness(Thickness::uniform(1.0))
                .corner_radius(8.0)
                .max_width(440.0)
                .content(bar)
                .into()
        };

        // Floating bottom-right toast overlay: never shifts or jumps page layout.
        let mut toast_items: Vec<View> = Vec::new();
        if let Some(err) = &self.error {
            toast_items.push(toast_card(
                InfoBar::new()
                    .is_open(true)
                    .is_closable(true)
                    .severity(InfoBarSeverity::Error)
                    .message(err.clone())
                    .on_closed(ctx.message(MainMsg::DismissError)),
            ));
        }
        if let Some(info) = &self.info {
            toast_items.push(toast_card(
                InfoBar::new()
                    .is_open(true)
                    .is_closable(true)
                    .severity(self.info_severity)
                    .message(info.clone())
                    .on_closed(ctx.message(MainMsg::DismissInfo)),
            ));
        }
        if self.page != "cleaner" {
            if let Some((title, msg)) = self.cleaner_state.background_banner() {
                toast_items.push(toast_card(
                    InfoBar::new()
                        .is_open(true)
                        .is_closable(false)
                        .severity(InfoBarSeverity::Informational)
                        .title(title)
                        .message(msg),
                ));
            }
        }

        let mut host_children: Vec<KeyedView> =
            vec![keyed(format!("page-scroll-{}", self.page), scroll)];
        if !toast_items.is_empty() {
            host_children.push(keyed(
                "page-toasts",
                StackPanel::new()
                    .spacing(8.0)
                    .horizontal_alignment(HorizontalAlignment::Right)
                    .vertical_alignment(VerticalAlignment::Bottom)
                    .margin(Thickness::new(20.0, 0.0, 24.0, 20.0))
                    .children(toast_items),
            ));
        }
        let content: View = Grid::new().keyed_children(host_children).into();

        let title_icon: View = match Image::new().source_file(&input.logo_path) {
            Ok(img) => img
                .width(18.0)
                .height(18.0)
                .vertical_alignment(VerticalAlignment::Center)
                .into(),
            Err(_) => FontIcon::new()
                .glyph("\u{E7F8}")
                .font_size(14.0)
                .vertical_alignment(VerticalAlignment::Center)
                .into(),
        };

        let title_header = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(8.0)
            .margin(Thickness::new(4.0, 0.0, 8.0, 0.0))
            .vertical_alignment(VerticalAlignment::Center)
            .children((
                title_icon,
                TextBlock::new()
                    .text("MagicDeck")
                    .font_size(12.5)
                    .font_weight(FontWeight::SEMI_BOLD)
                    .vertical_alignment(VerticalAlignment::Center),
                TextBlock::new()
                    .text(crate::maintenance::version::tag())
                    .font_size(11.0)
                    .foreground(colors.tertiary)
                    .vertical_alignment(VerticalAlignment::Center),
            ));

        let nav = NavigationView::new()
            .pane_display_mode(NavigationViewPaneDisplayMode::Left)
            .is_settings_visible(false)
            .is_back_button_visible(NavigationViewBackButtonVisible::Collapsed)
            .is_pane_toggle_button_visible(false)
            .is_pane_open(self.nav_pane_open)
            .open_pane_length(228.0)
            .on_is_pane_open_changed(ctx.callback(|open: bool| MainMsg::SetNavPaneOpen(open)))
            .keyed_menu_items(menu_views)
            .keyed_footer_menu_items(footer_views)
            .on_selected_tag_changed(
                ctx.callback(|tag: Option<Rc<str>>| MainMsg::NavigationSelected(tag.map(|s| s.to_string()))),
            )
            .content(content)
            .grid_row(1);

        let title_bar = TitleBar::new()
            .preferred_height(WindowTitleBarHeight::Standard)
            .is_back_button_visible(false)
            .is_pane_toggle_button_visible(true)
            .on_pane_toggle_requested(ctx.message(MainMsg::ToggleNavPane))
            .left_header(title_header)
            .horizontal_alignment(HorizontalAlignment::Stretch)
            .grid_row(0);

        let mut root: View = Grid::new()
            .rows([GridLength::Auto, GridLength::Star(1.0)])
            .children((title_bar, nav))
            .into();
        if self.page == "cleaner" {
            if let Some(dialog) = self.cleaner_state.confirm_dialog(ctx) {
                root = root.content_dialog(dialog);
            }
        }
        if self.page == "security" {
            if let Some(dialog) = self.security_state.confirm_dialog(ctx) {
                root = root.content_dialog(dialog);
            }
        }
        root
    }
}

impl MainWindow {
    fn start_next_performance_write(&mut self, ctx: &ComponentContext<Self>) {
        if self.performance_write_active {
            return;
        }
        let Some(request) = self.performance_write_queue.pop_front() else {
            return;
        };
        self.performance_write_active = true;
        let done = ctx.completion();
        if let Err(e) = std::thread::Builder::new()
            .name("md-perf-write".into())
            .spawn(move || {
                let message = match request {
                    PerformanceWrite::Mode(mode) => MainMsg::PerfModeDone {
                        mode,
                        res: privileged::run_action("performance-mode", mode, true),
                    },
                    PerformanceWrite::HunterGear(gear) => {
                        let arg = gear.to_string();
                        MainMsg::HunterGearDone {
                            gear,
                            res: privileged::run_action("hunter-gear", &arg, true),
                        }
                    }
                };
                let _ = done.complete(message);
            })
        {
            self.performance_write_active = false;
            let dropped = u32::try_from(self.performance_write_queue.len())
                .unwrap_or(u32::MAX)
                .saturating_add(1);
            self.performance_write_queue.clear();
            self.performance_writes_pending =
                self.performance_writes_pending.saturating_sub(dropped);
            self.error = Some(format!("无法启动性能设置任务：{e}"));
            self.refresh(ctx);
        }
    }

    fn enqueue_charge_write(
        &mut self,
        ctx: &ComponentContext<Self>,
        job: impl FnOnce() -> MainMsg + Send + 'static,
    ) {
        let done = ctx.completion();
        if charge_limit::enqueue_charge(move || {
            let _ = done.complete(job());
        }) {
            self.charge_writes_pending = self.charge_writes_pending.saturating_add(1);
        } else {
            self.error = Some(t("Could not start the charge settings task. Please try again."));
        }
    }

    fn start_gpu_oc_worker(&mut self, ctx: &ComponentContext<Self>, core: i32, memory: i32) {
        self.info = None;
        let done = ctx.completion();
        let started = submit_gpu_oc(
            &mut self.gpu_oc_draft,
            &mut self.gpu_oc_in_flight,
            GpuOffsets { core, memory },
            || {
                win32::spawn_bg("md-ui-gpu-oc", move || {
                    let result = privileged::run_action("gpu-oc", &format!("{core},{memory}"), true);
                    let _ = done.complete(MainMsg::GpuOcWorkerDone {
                        applied: (core, memory),
                        result,
                    });
                })
            },
        );
        self.error = (!started).then(|| "无法启动 GPU 超频工作线程，请重试".into());
    }

    fn navigate_to(&mut self, page: &str, ctx: &ComponentContext<Self>) {
        let normalized = normalize_page(page);
        if normalized == self.page {
            return;
        }
        self.security_focus_timer.take();
        self.page = normalized;
        self.error = None;
        self.info = None;
        self.on_enter_page(ctx);
        if let Some(domain) = domain_for_page(&self.page) {
            self.request_domain_refresh(domain, ctx);
        } else if refresh_on_page_entry(&self.page) {
            self.request_snapshot(ctx, false);
        }
    }

    fn request_domain_refresh(&mut self, domain: SnapshotDomain, ctx: &ComponentContext<Self>) {
        self.domain_refresh_gen = self.domain_refresh_gen.wrapping_add(1);
        let gen = self.domain_refresh_gen;
        let done = ctx.completion();
        win32::spawn_bg("md-ui-domain-snap", move || {
            let start = Instant::now();
            if domain == SnapshotDomain::System {
                crate::maintenance::autostart::invalidate_cache();
            } else if domain == SnapshotDomain::Performance {
                crate::features::power_tuning::invalidate_state_cache();
            }
            let patch = collect_domain_patch(domain);
            if std::env::var_os("MAGICDECK_PERF_LOG").is_some() {
                crate::maintenance::logger::info(&format!(
                    "domain snapshot {:?}: {} ms",
                    domain,
                    start.elapsed().as_millis()
                ));
            }
            let _ = done.complete(MainMsg::DomainPatchReady { gen, patch });
        });
    }

    fn invalidate_popup_views(&mut self, ctx: &ComponentContext<Self>) {
        self.security_state.invalidate_summary();
        self.popup_detail_dirty = true;
        if self.page == "security" {
            self.security_state.queue_summary_refresh(ctx);
        } else if self.page == "popup_blocker" && self.popup_reload_timer.is_none() {
            self.popup_reload_timer = Some(ctx.set_timeout(
                Duration::from_millis(150), MainMsg::PopupReloadDue,
            ));
        }
    }

    fn reload_popup_detail(&mut self) {
        self.popup_reload_timer.take();
        if self.popup_detail_loaded {
            self.popup_blocker_state.reload_from_disk();
        } else {
            self.popup_blocker_state.ensure_loaded();
            self.popup_detail_loaded = true;
        }
        self.popup_detail_dirty = false;
    }

    fn on_enter_page(&mut self, ctx: &ComponentContext<Self>) {
        if !is_sensor_page(&self.page) {
            crate::hardware::gpu_load::release_gpu_pdh();
            win32::note_gpu_consumer_idle();
        }
        match self.page.as_str() {
            "home" => {},
            "security" => self.security_state.enter(ctx),
            "auto_theme" => self.auto_theme_state.enter(),
            "drivers" if self.driver_catalog.is_none() && !self.drivers_loading => {
                self.start_drivers(ctx);
            }
            "popup_blocker" => {
                if !self.popup_detail_loaded || self.popup_detail_dirty {
                    self.reload_popup_detail();
                }
                if registry::read_hkcu_flag(registry::H_SUPER_KEY, "PopupBlocker.PendingPick")
                    == Some(true)
                {
                    let _ = registry::write_hkcu_flag(
                        registry::H_SUPER_KEY,
                        "PopupBlocker.PendingPick",
                        None,
                    );
                    let main_hwnd = MAIN_HWND.load(Ordering::SeqCst);
                    let _ = self.popup_blocker_state.update(
                        super::popup_blocker_page::PopupBlockerMsg::StartPicker,
                        main_hwnd,
                        ctx,
                    );
                }
            }
            "game_mode" => self.game_mode_state.ensure_loaded(ctx),
            _ => {}
        }
    }

    fn run_priv_async(&mut self, action: &'static str, arg: &str, ctx: &ComponentContext<Self>) {
        self.error = None;
        let arg_owned = arg.to_string();
        let done = ctx.completion();
        win32::spawn_bg("md-ui-priv", move || {
            let res = privileged::run_action(action, &arg_owned, true);
            let _ = done.complete(MainMsg::PrivDone(res));
        });
    }

    fn run_priv_quiet(&mut self, action: &'static str, arg: &str, ctx: &ComponentContext<Self>) {
        self.error = None;
        let arg_owned = arg.to_string();
        let done = ctx.completion();
        win32::spawn_bg("md-ui-priv", move || {
            let res = privileged::run_action(action, &arg_owned, true);
            let _ = done.complete(MainMsg::PrivDoneQuiet(res));
        });
    }

    fn start_snapshot(
        ctx: &ComponentContext<Self>,
        snapshots: &mut RefreshQueue,
        kind: RefreshKind,
    ) -> bool {
        let done = ctx.completion();
        start_queued_snapshot(snapshots, || {
            win32::spawn_bg("md-ui-snap", move || {
                let start = Instant::now();
                let msg = match kind {
                    RefreshKind::Bootstrap | RefreshKind::Full => {
                        crate::hardware::sensors::invalidate_full_cache();
                        crate::maintenance::autostart::invalidate_cache();
                        crate::features::power_tuning::invalidate_state_cache();
                        MainMsg::SnapshotReady(collect_snapshot(true))
                    }
                    RefreshKind::Telemetry => MainMsg::TelemetryReady(collect_live_snapshot()),
                };
                if std::env::var_os("MAGICDECK_PERF_LOG").is_some() {
                    crate::maintenance::logger::info(&format!(
                        "snapshot {:?}: {} ms", kind, start.elapsed().as_millis()
                    ));
                }
                let _ = done.complete(msg);
            })
        })
    }

    fn request_bootstrap(&mut self, ctx: &ComponentContext<Self>, force: bool) {
        if self.snapshots.request(force) {
            self.sensor_timer = if Self::start_snapshot(ctx, &mut self.snapshots, RefreshKind::Bootstrap) {
                None
            } else {
                Some(ctx.set_timeout(Duration::from_secs(3), MainMsg::RetryBootstrap))
            };
        }
    }

    fn start_refresh_snapshot(&mut self, ctx: &ComponentContext<Self>, kind: RefreshKind) {
        if Self::start_snapshot(ctx, &mut self.snapshots, kind) && kind == RefreshKind::Full {
            self.last_full_refresh = Instant::now();
        }
    }

    fn request_snapshot(&mut self, ctx: &ComponentContext<Self>, periodic: bool) {
        if self.snapshots.request(!periodic) {
            let kind = choose_refresh(periodic, self.last_full_refresh.elapsed());
            self.start_refresh_snapshot(ctx, kind);
        }
    }

    fn refresh(&mut self, ctx: &ComponentContext<Self>) {
        self.request_snapshot(ctx, false);
        ctx.input().on_refresh.call(());
    }

    fn start_drivers(&mut self, ctx: &ComponentContext<Self>) {
        self.drivers_loading = true;
        let done = ctx.completion();
        std::thread::spawn(move || {
            let res = drivers::fetch_catalog();
            let _ = done.complete(MainMsg::DriversDone(res));
        });
    }

    fn render_battery_display_merged(&self, ctx: &mut ViewContext<Self>, c: UiColors) -> Vec<View> {
        let mut out = self.render_charge(ctx, c);
        out.push(section_title(&t("Display")));
        out.extend(self.render_display(ctx, c));
        out.push(section_title(&t("Keep awake")));
        out.extend(self.render_keep_awake(ctx, c));
        out
    }

    fn render_input_merged(&self, ctx: &mut ViewContext<Self>, c: UiColors) -> Vec<View> {
        let mut out = self.render_hotkeys(ctx, c);
        if self.snap.keyboard.supported {
            out.push(section_title(&t("Keyboard")));
            out.extend(self.render_keyboard(ctx, c));
        }
        if self.snap.touchpad.present {
            out.push(section_title(&t("Touchpad")));
            out.extend(self.render_touchpad(ctx, c));
        }
        if self.snap.sound.spatial_supported {
            out.push(section_title(&t("Sound")));
            out.extend(self.render_sound(ctx, c));
        }
        out
    }

    fn render_page(&self, ctx: &mut ViewContext<Self>, c: UiColors) -> Vec<View> {
        match self.page.as_str() {
            "home" => self.render_home(ctx, c),
            "performance" | "power_mode" => self.render_power_mode(ctx, c),
            "gpu" => self.render_gpu(ctx, c),
            "cooling" => self.render_cooling(ctx, c),
            "battery_display" | "charge" | "display" | "awake" => {
                self.render_battery_display_merged(ctx, c)
            }
            "input" | "keyboard" | "fn" | "hotkeys" | "touchpad" | "audio" | "sound" => {
                self.render_input_merged(ctx, c)
            }
            "cleaner" | "cleanup" => self.cleaner_state.render(ctx, c),
            "security" => self.security_state.render(ctx, c),
            "auto_theme" => self.auto_theme_state.render(ctx, c),
            "popup_blocker" | "popup" => self.popup_blocker_state.render(ctx, c),
            "game_mode" | "gamemode" => self.game_mode_state.render(&self.snap, ctx, c),
            "drivers" => self.render_drivers(ctx, c),
            "system" => self.render_system(ctx, c),
            _ => self.render_home(ctx, c),
        }
    }

    fn render_home(&self, ctx: &mut ViewContext<Self>, c: UiColors) -> Vec<View> {
        let drivers_summary = if !self.driver_profile.bios_version.trim().is_empty() {
            format!("BIOS {} · 驱动与备份", self.driver_profile.bios_version.trim())
        } else {
            "官方驱动检测与本机备份".into()
        };
        super::home_page::render_home(
            HomeContext {
                snap: &self.snap,
                ram_trimming: self.ram_trimming,
                cleaner_summary: self.cleaner_state.home_summary(),
                security_summary: self.security_state.home_summary(),
                drivers_summary,
            },
            ctx,
            c,
        )
    }

    fn render_keep_awake(&self, ctx: &mut ViewContext<Self>, c: UiColors) -> Vec<View> {
        let ka = &self.snap.keep_awake;
        let remote = ka.remote_mode;
        let awake = ka.active;

        let stay_rows = vec![
            choice_row(
                &t("Off"),
                Some(&t("The laptop sleeps as Windows' power settings say.")),
                !awake,
                c,
                ctx.message(MainMsg::KeepAwakeChoice(0)),
            ),
            choice_row(
                &t("30 minutes"),
                None,
                awake && !remote && ka.chosen_minutes == Some(30),
                c,
                ctx.message(MainMsg::KeepAwakeChoice(1)),
            ),
            choice_row(
                &t("1 hour"),
                None,
                awake && !remote && ka.chosen_minutes == Some(60),
                c,
                ctx.message(MainMsg::KeepAwakeChoice(2)),
            ),
            choice_row(
                &t("2 hours"),
                None,
                awake && !remote && ka.chosen_minutes == Some(120),
                c,
                ctx.message(MainMsg::KeepAwakeChoice(3)),
            ),
            choice_row(
                &t("4 hours"),
                None,
                awake && !remote && ka.chosen_minutes == Some(240),
                c,
                ctx.message(MainMsg::KeepAwakeChoice(4)),
            ),
            choice_row(
                &t("Until turned off"),
                None,
                awake && !remote && ka.chosen_minutes.is_none(),
                c,
                ctx.message(MainMsg::KeepAwakeChoice(5)),
            ),
        ];

        let screen_desc = if remote {
            t("Remote mode turns the screen off: nobody is looking at it.")
        } else {
            t("Off: only the laptop stays awake; the screen still turns off and locks as usual.")
        };

        let while_rows = vec![
            toggle_row(
                None,
                &t("Keep the screen on"),
                Some(&screen_desc),
                ka.keep_screen_on && !remote,
                awake && !remote,
                c,
                ctx.callback(MainMsg::ToggleKeepScreenOn),
            ),
            toggle_row(
                None,
                &t("Stop apps showing you as away"),
                Some(&t("A harmless F15 key press after a minute without input keeps Teams, Slack and others from showing you as away.")),
                ka.keep_apps_active,
                awake,
                c,
                ctx.callback(MainMsg::ToggleKeepAppsActive),
            ),
        ];

        let remote_rows = vec![toggle_row(
            None,
            &t("Remote mode"),
            Some(&t("For work that runs while you're away (a long task, a build, a download): stays awake, turns the screen off and keeps running with the lid closed, on the charger and on battery. Off puts everything back.")),
            remote,
            true,
            c,
            ctx.callback(MainMsg::ToggleRemoteMode),
        )];

        let lid_rows = vec![
            toggle_row(
                None,
                &t("Keep running on the charger"),
                Some(&t("For an external monitor, or remote work at the desk.")),
                self.snap.lid_keep_ac,
                !remote,
                c,
                ctx.callback(MainMsg::ToggleLidAc),
            ),
            toggle_row(
                None,
                &t("Keep running on battery"),
                Some(&t("Careful in a bag: a closed laptop that keeps running gets warm and drains the battery.")),
                self.snap.lid_keep_dc,
                !remote,
                c,
                ctx.callback(MainMsg::ToggleLidDc),
            ),
        ];

        vec![
            section_title(&t("Stay awake")),
            grouped_card_with_dividers(stay_rows, c),
            section_title(&t("While awake")),
            grouped_card_with_dividers(while_rows, c),
            section_title(&t("Away from the laptop")),
            grouped_card_with_dividers(remote_rows, c),
            section_title(&t("When the lid closes")),
            grouped_card_with_dividers(lid_rows, c),
        ]
    }

    fn render_charge(&self, ctx: &mut ViewContext<Self>, c: UiColors) -> Vec<View> {
        let s = &self.snap;
        let sel_id = s
            .charge
            .selected_id
            .as_deref()
            .or(s.charge.current.as_deref())
            .or(s.charge.chosen.as_deref());
        let custom_profiles = &s.charge.custom_profiles;
        let selected_custom = sel_id
            .and_then(|id| custom_profiles.iter().find(|p| p.id == id));
        let custom_selected = selected_custom.is_some();

        // Top battery & active charge scheme summary card
        let active_scheme_label = if s.charge.once {
            "单次满充至 100%（拔电自动恢复原方案）".to_string()
        } else if let Some(p) = selected_custom {
            format!("{} · {}–{}%", p.name, p.start, p.end)
        } else {
            match sel_id {
                Some("Home") => t("Home · 40–70%"),
                Some("Office") => t("Office · 70–90%"),
                Some("Travel") => t("Travel · 95–100%"),
                Some("Off") => t("Off · always 100%"),
                _ => "未读取到硬件方案".to_string(),
            }
        };

        let mut power_meta_parts: Vec<String> = Vec::new();
        if s.power.charging {
            power_meta_parts.push(t("Charging"));
        } else if s.power.plugged_in {
            power_meta_parts.push("已接通电源".to_string());
        } else {
            power_meta_parts.push(t("On battery"));
        }
        if let Some(w) = s.battery_watts {
            if w.abs() >= 0.05 {
                power_meta_parts.push(format!("{:.1} W", w.abs()));
            }
        }
        if s.power.plugged_in {
            if let Some(cw) = s.sensors.charger_watts {
                power_meta_parts.push(format!("电源 {cw} W"));
            }
            if s.power.charging {
                if let (Some(cur_pct), Some(bh), Some(w)) =
                    (s.power.percent, &s.battery_health, s.battery_watts)
                {
                    let target_pct = charge_limit::effective_target_percent(
                        s.charge.once,
                        s.charge.current.as_deref().or(s.charge.chosen.as_deref()),
                        Some(s.charge.custom_end),
                        s.sensors.charge_end,
                    );
                    if let Some(mins) =
                        charge_limit::estimate_charge_minutes(cur_pct, target_pct, bh.full_mwh, w)
                    {
                        if mins >= 60 {
                            power_meta_parts.push(format!(
                                "约 {} 小时 {} 分充至 {}%",
                                mins / 60,
                                mins % 60,
                                target_pct
                            ));
                        } else if mins > 0 {
                            power_meta_parts.push(format!("约 {mins} 分钟充至 {target_pct}%"));
                        }
                    }
                }
            }
        }

        let health_line = if let Some(bh) = &s.battery_health {
            let full_wh = format!("{:.1}", bh.full_mwh as f64 / 1000.0);
            let des_wh = format!("{:.1}", bh.designed_mwh as f64 / 1000.0);
            let mut txt = format!(
                "电池健康 {}% · {full_wh} / {des_wh} Wh",
                bh.health_percent
            );
            if let Some(cycles) = bh.cycles {
                txt.push_str(&format!(" · {cycles} 次循环"));
            }
            Some(txt)
        } else {
            None
        };

        let pct_txt = s
            .power
            .percent
            .map(|v| format!("{v}%"))
            .unwrap_or_else(|| "—".into());
        let pct_label = TextBlock::new()
            .text(pct_txt)
            .font_size(15.0)
            .font_weight(FontWeight::SEMI_BOLD)
            .horizontal_alignment(HorizontalAlignment::Center)
            .vertical_alignment(VerticalAlignment::Center);
        let pct_ring: View = if let Some(pct) = s.power.percent {
            Grid::new()
                .width(62.0)
                .height(62.0)
                .children((
                    ProgressRing::new()
                        .is_indeterminate(false)
                        .minimum(0.0)
                        .maximum(100.0)
                        .value(pct as f64)
                        .width(62.0)
                        .height(62.0),
                    pct_label,
                ))
                .into()
        } else {
            Grid::new()
                .width(62.0)
                .height(62.0)
                .children((pct_label,))
                .into()
        };

        let mut summary_lines: Vec<View> = vec![
            TextBlock::new()
                .text(format!("当前方案：{active_scheme_label}"))
                .font_size(15.0)
                .font_weight(FontWeight::SEMI_BOLD)
                .text_wrapping(TextWrapping::Wrap)
                .into(),
            TextBlock::new()
                .text(power_meta_parts.join(" · "))
                .font_size(13.0)
                .foreground(c.secondary)
                .text_wrapping(TextWrapping::Wrap)
                .into(),
        ];
        if let Some(hl) = health_line {
            summary_lines.push(
                TextBlock::new()
                    .text(hl)
                    .font_size(12.0)
                    .foreground(c.tertiary)
                    .text_wrapping(TextWrapping::Wrap)
                    .into(),
            );
        }
        let summary_card: View = Border::new()
            .background(Brush::Theme(ThemeBrush::CardBackground))
            .border_brush(Brush::Theme(ThemeBrush::CardStroke))
            .border_thickness(Thickness::uniform(1.0))
            .corner_radius(8.0)
            .padding(Thickness::new(18.0, 14.0, 18.0, 14.0))
            .content(
                Grid::new()
                    .columns([GridLength::Star(1.0), GridLength::Auto])
                    .column_spacing(14.0)
                    .children((
                        StackPanel::new()
                            .spacing(4.0)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(0)
                            .children(summary_lines),
                        Border::new()
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(1)
                            .content(pct_ring),
                    )),
            )
            .into();

        let mut presets = vec![
            choice_row(
                &t("Home · 40–70%"),
                Some(&t("Best for a laptop that lives on the charger: the battery stays in its gentlest range.")),
                !s.charge.once && sel_id == Some("Home"),
                c,
                ctx.message(MainMsg::ChargePreset("Home")),
            ),
            choice_row(
                &t("Office · 70–90%"),
                Some(&t("More charge for meetings away from the desk, still easier on the battery.")),
                !s.charge.once && sel_id == Some("Office"),
                c,
                ctx.message(MainMsg::ChargePreset("Office")),
            ),
            choice_row(
                &t("Travel · 95–100%"),
                Some(&t("Full battery for a day on the road.")),
                !s.charge.once && sel_id == Some("Travel"),
                c,
                ctx.message(MainMsg::ChargePreset("Travel")),
            ),
            choice_row(
                &t("Off · always 100%"),
                Some(&t("No limit: the battery charges fully every time.")),
                !s.charge.once && sel_id == Some("Off"),
                c,
                ctx.message(MainMsg::ChargePreset("Off")),
            ),
        ];

        // Custom named charge schemes aligned identically with built-in rows (no double padding).
        for p in custom_profiles {
            let is_sel = !s.charge.once && sel_id == Some(p.id.as_str());
            let radio: View = if is_sel {
                Border::new()
                    .width(18.0)
                    .height(18.0)
                    .corner_radius(9.0)
                    .border_brush(c.accent)
                    .border_thickness(Thickness::uniform(5.0))
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(0)
                    .into()
            } else {
                Border::new()
                    .width(18.0)
                    .height(18.0)
                    .corner_radius(9.0)
                    .border_brush(c.control_stroke)
                    .border_thickness(Thickness::uniform(1.5))
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(0)
                    .into()
            };
            let row_label = format!("{} · {}–{}%", p.name, p.start, p.end);
            let row_sub = format!("自定义方案 · 低于 {}% 开始充电，充至 {}% 停止", p.start, p.end);
            let id_apply = p.id.clone();
            let id_edit = p.id.clone();
            let id_del = p.id.clone();
            let row: View = Grid::new()
                .columns([GridLength::Star(1.0), GridLength::Auto])
                .column_spacing(8.0)
                .children((
                    Border::new()
                        .pointer_cursor(InputSystemCursorShape::Hand)
                        .grid_column(0)
                        .content(
                            Button::new()
                                .style(ButtonStyle::Subtle)
                                .horizontal_alignment(HorizontalAlignment::Stretch)
                                .horizontal_content_alignment(HorizontalAlignment::Stretch)
                                .padding(Thickness::new(18.0, 13.0, 12.0, 13.0))
                                .on_click(ctx.message(MainMsg::ApplySavedCustomCharge(id_apply)))
                                .content(
                                    Grid::new()
                                        .columns([GridLength::Auto, GridLength::Star(1.0)])
                                        .column_spacing(14.0)
                                        .children((
                                            radio,
                                            StackPanel::new()
                                                .spacing(2.0)
                                                .vertical_alignment(VerticalAlignment::Center)
                                                .grid_column(1)
                                                .children((
                                                    TextBlock::new()
                                                        .text(row_label)
                                                        .font_size(14.0),
                                                    TextBlock::new()
                                                        .text(row_sub)
                                                        .font_size(12.0)
                                                        .foreground(c.secondary)
                                                        .text_wrapping(TextWrapping::Wrap),
                                                )),
                                        )),
                                ),
                        ),
                    StackPanel::new()
                        .orientation(Orientation::Horizontal)
                        .spacing(6.0)
                        .vertical_alignment(VerticalAlignment::Center)
                        .margin(Thickness::new(0.0, 0.0, 14.0, 0.0))
                        .grid_column(1)
                        .children((
                            compact_btn(
                                "编辑",
                                false,
                                true,
                                ctx.message(MainMsg::OpenCustomChargeEditor(Some(id_edit))),
                            ),
                            compact_btn(
                                "删除",
                                false,
                                self.charge_writes_pending == 0,
                                ctx.message(MainMsg::DeleteCustomCharge(id_del)),
                            ),
                        )),
                ))
                .into();
            presets.push(row);
        }

        if !self.custom_charge_editing
            && custom_profiles.len() < charge_limit::MAX_CUSTOM_PROFILES
        {
            let count_hint = if custom_profiles.is_empty() {
                format!(
                    "可创建最多 {} 个自定义命名充电方案，与内置方案及托盘菜单同步",
                    charge_limit::MAX_CUSTOM_PROFILES
                )
            } else {
                format!(
                    "已保存 {} / {} 个自定义方案",
                    custom_profiles.len(),
                    charge_limit::MAX_CUSTOM_PROFILES
                )
            };
            presets.push(button_row(
                "＋ 新建自定义充电方案",
                Some(&count_hint),
                "新建方案",
                true,
                c,
                ctx.message(MainMsg::OpenCustomChargeEditor(None)),
            ));
        }

        if self.custom_charge_editing {
            let start_p = self.custom_charge_start;
            let end_p = self.custom_charge_end;
            let editing_existing = self.custom_charge_edit_id.as_deref().and_then(|id| {
                custom_profiles.iter().find(|p| p.id == id)
            });
            let editing_active = editing_existing
                .is_some_and(|p| sel_id == Some(p.id.as_str()));
            let range_changed = editing_existing
                .is_none_or(|p| p.start != start_p || p.end != end_p);
            let editor_title = if editing_existing.is_some() {
                "编辑自定义充电方案"
            } else {
                "新建自定义充电方案"
            };

            let quick_chips = StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(6.0)
                .children((
                    TextBlock::new()
                        .text("常用区间：")
                        .font_size(12.0)
                        .foreground(c.secondary)
                        .vertical_alignment(VerticalAlignment::Center),
                    compact_btn(
                        "40–80%",
                        start_p == 40 && end_p == 80,
                        true,
                        ctx.message(MainMsg::CustomChargePreset { start: 40, end: 80 }),
                    ),
                    compact_btn(
                        "50–80%",
                        start_p == 50 && end_p == 80,
                        true,
                        ctx.message(MainMsg::CustomChargePreset { start: 50, end: 80 }),
                    ),
                    compact_btn(
                        "60–85%",
                        start_p == 60 && end_p == 85,
                        true,
                        ctx.message(MainMsg::CustomChargePreset { start: 60, end: 85 }),
                    ),
                    compact_btn(
                        "75–95%",
                        start_p == 75 && end_p == 95,
                        true,
                        ctx.message(MainMsg::CustomChargePreset { start: 75, end: 95 }),
                    ),
                ));

            let editor_actions: View = if editing_active && !range_changed {
                StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(8.0)
                    .children((
                        Button::new()
                            .style(ButtonStyle::Accent)
                            .content("保存名称")
                            .on_click(ctx.message(MainMsg::SaveCustomCharge)),
                        Button::new()
                            .content("取消")
                            .on_click(ctx.message(MainMsg::CancelCustomChargeEditor)),
                    ))
                    .into()
            } else if editing_active {
                StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(8.0)
                    .children((
                        Button::new()
                            .style(ButtonStyle::Accent)
                            .content("保存并应用")
                            .on_click(ctx.message(MainMsg::SaveAndApplyCustomCharge)),
                        Button::new()
                            .content("取消")
                            .on_click(ctx.message(MainMsg::CancelCustomChargeEditor)),
                    ))
                    .into()
            } else {
                StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(8.0)
                    .children((
                        Button::new()
                            .content("仅保存")
                            .on_click(ctx.message(MainMsg::SaveCustomCharge)),
                        Button::new()
                            .style(ButtonStyle::Accent)
                            .content("保存并启用")
                            .on_click(ctx.message(MainMsg::SaveAndApplyCustomCharge)),
                        Button::new()
                            .content("取消")
                            .on_click(ctx.message(MainMsg::CancelCustomChargeEditor)),
                    ))
                    .into()
            };
            presets.push(
                Border::new()
                    .padding(Thickness::new(18.0, 12.0, 18.0, 14.0))
                    .content(
                        StackPanel::new().spacing(10.0).children((
                            TextBlock::new()
                                .text(editor_title)
                                .font_size(14.0)
                                .font_weight(FontWeight::SEMI_BOLD),
                            TextBox::new()
                                .placeholder_text("方案名称（例如：工位常插电、夜间养护）")
                                .text(self.custom_charge_name_draft.clone())
                                .on_text_changed(ctx.callback(|v: Rc<str>| MainMsg::CustomChargeName(v.to_string()))),
                            quick_chips,
                            stepper_row(
                                "开始充电阈值",
                                Some("30% – 95%（电量低于此值时启动充电）"),
                                &format!("{start_p}%"),
                                start_p > 30,
                                start_p.saturating_add(5) <= end_p && start_p < 95,
                                c,
                                ctx.message(MainMsg::CustomChargeStart(start_p.saturating_sub(5))),
                                ctx.message(MainMsg::CustomChargeStart(start_p.saturating_add(5))),
                            ),
                            stepper_row(
                                "停止充电阈值",
                                Some("高于起始至少 5%，不超过 100%"),
                                &format!("{end_p}%"),
                                end_p > start_p.saturating_add(5) && end_p > 40,
                                end_p < 100,
                                c,
                                ctx.message(MainMsg::CustomChargeEnd(end_p.saturating_sub(5))),
                                ctx.message(MainMsg::CustomChargeEnd(end_p.saturating_add(5))),
                            ),
                            editor_actions,
                        )),
                    )
                    .into(),
            );
        }

        if let Some(ref mismatch) = s.charge.ec_mismatch {
            presets.push(info_row(
                Some("\u{E7BA}"),
                "阈值回读提示",
                Some(mismatch),
                None,
                c,
            ));
        }

        let usable_once = s.charge.once
            || matches!(sel_id, Some("Home" | "Office" | "Travel"))
            || custom_selected;
        let once_desc = if usable_once {
            t("A full battery this one time, for a trip. The limit comes back by itself when you unplug.")
        } else {
            t("Pick Home, Office or Travel first: this charges fully once, then goes back to that limit.")
        };

        let mut charge_extras = vec![toggle_row(
            Some("\u{E83F}"),
            &t("Charge to 100% once"),
            Some(&once_desc),
            s.charge.once,
            usable_once,
            c,
            ctx.callback(MainMsg::ToggleChargeOnce),
        )];
        if s.charge.turbo_supported {
            charge_extras.push(toggle_row(
                Some("\u{E945}"),
                &t("Charge Turbo"),
                Some(&t("Faster charging when supported by BIOS; generates extra heat.")),
                s.charge.turbo_enabled,
                true,
                c,
                ctx.callback(MainMsg::ToggleChargeTurbo),
            ));
        }
        if self.battery_report_loading {
            charge_extras.push(info_row(
                Some("\u{E9F9}"),
                &t("Battery report"),
                Some(&t("This takes a few seconds.")),
                None,
                c,
            ));
        } else {
            charge_extras.push(action_row(
                Some("\u{E9F9}"),
                &t("Battery report"),
                Some(&t("Windows' detailed history: capacity over time, recent use and battery life, in the browser.")),
                None,
                c,
                ctx.message(MainMsg::OpenBatteryReport),
            ));
        }

        let pt = &s.power_tuning;
        let sleep_sel = match pt.sleep_hibernate_dc_secs {
            0 => 0,
            1..=1800 => 1,
            1801..=3600 => 2,
            _ => 3,
        };
        let saver_sel = match pt.battery_saver_threshold {
            0 => 0,
            1..=20 => 1,
            21..=30 => 2,
            _ => 3,
        };
        let dim_sel = match pt.auto_saver_dim_delta {
            0 => 0,
            1..=15 => 1,
            16..=20 => 2,
            _ => 3,
        };
        let auto_saver_sub =
            t("Automatically reduces power draw on battery and restores settings on AC.");

        let power_guard_rows = vec![
            combo_row_width(
                &t("Sleep protection (S0 → S4 on battery)"),
                vec![
                    t("Off"),
                    t("After 30 minutes"),
                    t("After 1 hour"),
                    t("After 2 hours"),
                ],
                Some(sleep_sel),
                DYNAMIC_COMBO_MIN_WIDTH,
                ctx.callback(MainMsg::SleepHibernateDcIdx),
            ),
            combo_row_width(
                &t("Windows Battery Saver threshold"),
                vec![t("Off"), "20%".into(), "30%".into(), t("Always")],
                Some(saver_sel),
                DYNAMIC_COMBO_MIN_WIDTH,
                ctx.callback(MainMsg::BatterySaverThresholdIdx),
            ),
            toggle_row(
                None,
                &t("Battery Auto-Saver"),
                Some(&auto_saver_sub),
                pt.auto_saver_enabled,
                true,
                c,
                ctx.callback(MainMsg::ToggleAutoSaver),
            ),
            toggle_row(
                None,
                &t("Disable CPU Turbo Boost on battery"),
                None,
                pt.auto_saver_disable_turbo,
                pt.auto_saver_enabled,
                c,
                ctx.callback(MainMsg::ToggleAutoSaverTurbo),
            ),
            combo_row_width(
                "离电自动降低屏幕亮度",
                vec![
                    t("No brightness reduction"),
                    t("Dim screen by 15%"),
                    t("Dim screen by 20%"),
                    t("Dim screen by 30%"),
                ],
                Some(dim_sel),
                DYNAMIC_COMBO_MIN_WIDTH,
                ctx.callback(MainMsg::AutoSaverDimDeltaIdx),
            ),
        ];

        let mut out = vec![
            summary_card,
            section_title("充电保护方案"),
            grouped_card_with_dividers(presets, c),
            section_title("快充与电池工具"),
            grouped_card_with_dividers(charge_extras, c),
            section_title("离电休眠与自动省电"),
            grouped_card_with_dividers(power_guard_rows, c),
        ];
        if self.battery_report_loading {
            out.push(ProgressBar::new().is_indeterminate(true).into());
        }
        out
    }

    fn render_keyboard(&self, ctx: &mut ViewContext<Self>, c: UiColors) -> Vec<View> {
        let kb = &self.snap.keyboard;
        let cur = kb.current.as_deref();
        let mut bright_rows = vec![
            choice_row(&t("Off"), None, cur == Some("Off"), c, ctx.message(MainMsg::KbLight("Off"))),
            choice_row(&t("Dim"), None, cur == Some("Dim"), c, ctx.message(MainMsg::KbLight("Dim"))),
            choice_row(&t("Bright"), None, cur == Some("Bright"), c, ctx.message(MainMsg::KbLight("Bright"))),
        ];
        if kb.auto_supported {
            bright_rows.push(choice_row(
                &t("Auto"),
                Some(&t("Follows the room's light: on in the dark, off in bright light.")),
                cur == Some("Auto"),
                c,
                ctx.message(MainMsg::KbLight("Auto")),
            ));
        }

        let idle_rows = vec![
            choice_row(&t("Stay on"), None, kb.idle_seconds == 0, c, ctx.message(MainMsg::KbTimeout("0"))),
            choice_row(&t("After 15 s"), None, kb.idle_seconds == 15, c, ctx.message(MainMsg::KbTimeout("15"))),
            choice_row(&t("After 30 s"), None, kb.idle_seconds == 30, c, ctx.message(MainMsg::KbTimeout("30"))),
            choice_row(&t("After 1 min"), None, kb.idle_seconds == 60, c, ctx.message(MainMsg::KbTimeout("60"))),
            choice_row(&t("After 5 min"), None, kb.idle_seconds == 300, c, ctx.message(MainMsg::KbTimeout("300"))),
        ];

        let lang = crate::i18n::resolved_lang();
        let kb_auto_mode = kb_auto_mode_from_flags(kb.theme_enabled, kb.schedule_enabled);
        let kb_auto_idx = KB_AUTO_MODE_OPTIONS
            .iter()
            .position(|&m| m == kb_auto_mode);
        let sys_mode_txt = if kb.system_dark_mode {
            "深色模式"
        } else {
            "浅色模式"
        };
        let auto_sub = match kb_auto_mode {
            KbAutoMode::Off => tr_ui(
                "Keep keyboard backlight under manual control.",
                "不按时间或系统主题自动调节键盘背光。",
                "Управлять подсветкой клавиатуры только вручную.",
            ),
            KbAutoMode::FollowTheme => {
                if kb.theme_paused {
                    format!(
                        "当前系统为{sys_mode_txt} · 手动调节暂停中，下次切换深浅色时恢复"
                    )
                } else {
                    format!("根据 Windows 深色 / 浅色模式自动切换（当前为{sys_mode_txt}）")
                }
            }
            KbAutoMode::Schedule => {
                if kb.schedule_paused {
                    "当前时段已被手动调节暂停，将在下一切换整点自动恢复".to_string()
                } else {
                    t("Turns the keyboard light on and off at whole hours.")
                }
            }
        };

        let mut auto_rows: Vec<View> = vec![combo_row_enabled_sub(
            &tr_ui("Automatic mode", "自动切换方式", "Режим автопереключения"),
            Some(&auto_sub),
            vec![
                tr_ui("Off", "关闭", "Выкл"),
                tr_ui(
                    "Follow Windows theme",
                    "跟随系统深浅",
                    "Следовать теме Windows",
                ),
                tr_ui("Scheduled", "定时计划", "По расписанию"),
            ],
            kb_auto_idx,
            DYNAMIC_COMBO_MIN_WIDTH,
            kb.supported,
            format!("kb-auto-mode-{lang}-{}", self.kb_auto_revision),
            c,
            ctx.callback(MainMsg::KbAutoModeSelect),
        )];

        match kb_auto_mode {
            KbAutoMode::Off => {}
            KbAutoMode::FollowTheme => {
                let level_labels: Vec<String> = vec![t("Off"), t("Dim"), t("Bright")];
                let theme_idx = |lvl: &str| -> usize {
                    crate::features::keyboard_light::THEME_LEVELS
                        .iter()
                        .position(|&x| x == lvl)
                        .unwrap_or(0)
                };
                auto_rows.push(combo_row_enabled(
                    "浅色系统背光",
                    level_labels.clone(),
                    Some(theme_idx(&kb.theme_light_level)),
                    DYNAMIC_COMBO_MIN_WIDTH,
                    kb.supported,
                    format!("kb-theme-light-{lang}"),
                    ctx.callback(MainMsg::KbThemeLight),
                ));
                auto_rows.push(combo_row_enabled(
                    "深色系统背光",
                    level_labels,
                    Some(theme_idx(&kb.theme_dark_level)),
                    DYNAMIC_COMBO_MIN_WIDTH,
                    kb.supported,
                    format!("kb-theme-dark-{lang}"),
                    ctx.callback(MainMsg::KbThemeDark),
                ));
            }
            KbAutoMode::Schedule => {
                let hours: Vec<String> = (0..24).map(|h| format!("{h:02}:00")).collect();
                let sched_lvl_idx = KB_SCHEDULE_LEVELS
                    .iter()
                    .position(|&lvl| lvl == kb.schedule_level)
                    .or(Some(0));
                auto_rows.push(combo_row_enabled(
                    &t("Turn on at"),
                    hours.clone(),
                    Some((kb.schedule_start_hour % 24) as usize),
                    DYNAMIC_COMBO_MIN_WIDTH,
                    kb.supported,
                    format!("kb-sched-start-{lang}"),
                    ctx.callback(MainMsg::KbScheduleStart),
                ));
                auto_rows.push(combo_row_enabled(
                    &t("Turn off at"),
                    hours,
                    Some((kb.schedule_end_hour % 24) as usize),
                    DYNAMIC_COMBO_MIN_WIDTH,
                    kb.supported,
                    format!("kb-sched-end-{lang}"),
                    ctx.callback(MainMsg::KbScheduleEnd),
                ));
                auto_rows.push(combo_row_enabled(
                    &t("Scheduled brightness"),
                    vec![t("Dim"), t("Bright")],
                    sched_lvl_idx,
                    DYNAMIC_COMBO_MIN_WIDTH,
                    kb.supported,
                    format!("kb-sched-level-{lang}"),
                    ctx.callback(MainMsg::KbScheduleLevelIdx),
                ));
            }
        }

        let mut items = Vec::new();
        if !kb.supported {
            items.push(grouped_card_with_dividers(
                vec![info_row(
                    Some("\u{E7BA}"),
                    &t("Keyboard backlight is controlled by hardware (F3) on this model."),
                    None,
                    None,
                    c,
                )],
                c,
            ));
        }
        items.push(section_title(&t("Brightness")));
        items.push(dimmed_card(bright_rows, kb.supported, c));
        items.push(section_title(&tr_ui(
            "Automatic backlight",
            "自动背光控制",
            "Автоподсветка",
        )));
        items.push(dimmed_card(auto_rows, kb.supported, c));
        items.push(section_title(&t("Turn off when idle")));
        items.push(dimmed_card(idle_rows, kb.supported, c));
        let smart_rows = vec![
            toggle_row(
                None,
                &t("Turn off when screen is locked (Win+L)"),
                Some(&t("Automatically turns off keyboard backlight on lock and restores it on unlock.")),
                kb.off_on_lock,
                kb.supported,
                c,
                ctx.callback(MainMsg::ToggleKbOffOnLock),
            ),
            toggle_row(
                None,
                &t("Turn off on low battery (≤ 20%)"),
                Some(&t("Saves power when battery drops to 20% or below and restores on AC.")),
                kb.off_on_low_battery,
                kb.supported,
                c,
                ctx.callback(MainMsg::ToggleKbOffOnLowBattery),
            ),
        ];
        items.push(section_title(&t("Smart backlight")));
        items.push(dimmed_card(smart_rows, kb.supported, c));
        items
    }

    fn render_hotkeys(&self, ctx: &mut ViewContext<Self>, c: UiColors) -> Vec<View> {
        let hk = &self.snap.hotkeys;
        let fn_cur = hk.fn_mode.as_deref();
        let mut out = vec![
            section_title(&t("Fn lock")),
            grouped_card_with_dividers(
                vec![
                    choice_row(
                        &t("Standard F-keys (F5 = reload)"),
                        Some(&t("F1-F12 work as F-keys. Hold Fn for volume, brightness and so on.")),
                        fn_cur == Some("Standard") || fn_cur.is_none(),
                        c,
                        ctx.message(MainMsg::FnMode("Standard")),
                    ),
                    choice_row(
                        &t("Media keys (F5 = volume)"),
                        Some(&t("Keys change volume, brightness and so on. Hold Fn for F1-F12.")),
                        fn_cur == Some("Media"),
                        c,
                        ctx.message(MainMsg::FnMode("Media")),
                    ),
                ],
                c,
            ),
        ];
        let lang = crate::i18n::resolved_lang();
        let mut action_items: Vec<String> =
            HOTKEY_IDS.iter().map(|&(_, label)| t(label)).collect();
        action_items.push(t("Custom"));

        out.push(section_title(&t("F10 – F12 keys")));
        let mut hk_rows: Vec<View> = Vec::new();
        for (slot, key, cur, cmd) in [
            (0usize, "F10", hk.f10_action.as_str(), hk.f10_command.as_deref()),
            (1usize, "F11", hk.f11_action.as_str(), hk.f11_command.as_deref()),
            (2usize, "F12", hk.f12_action.as_str(), hk.f12_command.as_deref()),
        ] {
            let key_supported = key == "F10" || hk.f11_f12_supported;
            let sub = (!key_supported).then(|| t("Hardware PrtScr / Ins key on this model."));
            hk_rows.push(combo_row_enabled_sub(
                key,
                sub.as_deref(),
                action_items.clone(),
                Some(hotkey_combo_index(cur)),
                DYNAMIC_COMBO_MIN_WIDTH,
                key_supported,
                format!("hotkey-{key}-{lang}-{}", self.hotkey_revisions[slot]),
                c,
                ctx.callback(move |idx| MainMsg::HotkeyComboSelect { key, idx }),
            ));
            if key_supported && cur.eq_ignore_ascii_case("Custom") {
                let (prog_title, prog_sub) = if let Some(path) = cmd {
                    let fname = std::path::Path::new(path)
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| path.to_string());
                    (tf("Program: {0}", &[&fname]), Some(path))
                } else {
                    (t("Choose a program…"), None)
                };
                let left_view: View = if let Some(path) = prog_sub {
                    StackPanel::new()
                        .spacing(2.0)
                        .vertical_alignment(VerticalAlignment::Center)
                        .grid_column(0)
                        .children((
                            TextBlock::new()
                                .text(prog_title)
                                .font_size(13.0)
                                .text_wrapping(TextWrapping::Wrap),
                            TextBlock::new()
                                .text(path.to_string())
                                .font_size(12.0)
                                .foreground(c.secondary)
                                .text_wrapping(TextWrapping::Wrap),
                        ))
                        .into()
                } else {
                    TextBlock::new()
                        .text(prog_title)
                        .font_size(13.0)
                        .foreground(c.secondary)
                        .vertical_alignment(VerticalAlignment::Center)
                        .grid_column(0)
                        .into()
                };
                hk_rows.push(
                    Border::new()
                        .padding(Thickness::new(18.0, 10.0, 18.0, 10.0))
                        .content(
                            Grid::new()
                                .columns([GridLength::Star(1.0), GridLength::Auto])
                                .column_spacing(12.0)
                                .children((
                                    left_view,
                                    Border::new()
                                        .vertical_alignment(VerticalAlignment::Center)
                                        .grid_column(1)
                                        .content(hand_btn_wide(
                                            &t("Choose a program…"),
                                            false,
                                            true,
                                            0.0,
                                            ctx.message(MainMsg::HotkeyChooseProgram(key)),
                                        )),
                                )),
                        )
                        .into(),
                );
            }
        }
        out.push(grouped_card_with_dividers(hk_rows, c));
        out
    }

    fn render_touchpad(&self, ctx: &mut ViewContext<Self>, c: UiColors) -> Vec<View> {
        let tp = &self.snap.touchpad;
        let vib = tp.vibration.as_deref();
        let press = tp.press_sensitivity.as_deref();
        vec![
            section_title(&t("Vibration")),
            grouped_card_with_dividers(
                vec![
                    choice_row(&t("Soft"), None, vib == Some("Soft"), c, ctx.message(MainMsg::TouchpadVibration("Soft"))),
                    choice_row(&t("Medium"), None, vib == Some("Medium"), c, ctx.message(MainMsg::TouchpadVibration("Medium"))),
                    choice_row(&t("Strong"), None, vib == Some("Strong"), c, ctx.message(MainMsg::TouchpadVibration("Strong"))),
                ],
                c,
            ),
            section_title(&t("Press")),
            grouped_card_with_dividers(
                vec![
                    choice_row(
                        &t("Less sensitive"),
                        Some(&t("A click needs a firmer press.")),
                        press == Some("LessSensitive"),
                        c,
                        ctx.message(MainMsg::TouchpadPress("LessSensitive")),
                    ),
                    choice_row(
                        &t("More sensitive"),
                        Some(&t("A light press is enough to click.")),
                        press == Some("MoreSensitive"),
                        c,
                        ctx.message(MainMsg::TouchpadPress("MoreSensitive")),
                    ),
                ],
                c,
            ),
            section_title(&t("Gestures")),
            grouped_card_with_dividers(
                vec![
                    toggle_row(
                        None,
                        &t("Brightness on the left edge"),
                        Some(&t("Slide one finger up or down along the left edge.")),
                        tp.brightness_edge,
                        true,
                        c,
                        ctx.callback(MainMsg::TouchpadBrightnessEdge),
                    ),
                    toggle_row(
                        None,
                        &t("Volume on the right edge"),
                        Some(&t("Slide one finger up or down along the right edge.")),
                        tp.volume_edge,
                        true,
                        c,
                        ctx.callback(MainMsg::TouchpadVolumeEdge),
                    ),
                    toggle_row(
                        None,
                        &t("Knuckle double-tap takes a screenshot"),
                        Some(&t("Knock twice on the touchpad with a knuckle; the whole screen is saved to Pictures\\Screenshots.")),
                        tp.knuckle_screenshot,
                        true,
                        c,
                        ctx.callback(MainMsg::TouchpadKnuckle),
                    ),
                ],
                c,
            ),
        ]
    }

    fn render_sound(&self, ctx: &mut ViewContext<Self>, c: UiColors) -> Vec<View> {
        let spatial = self.snap.sound.spatial_audio;
        vec![grouped_card_with_dividers(
            vec![
                choice_row(
                    &t("Spatial"),
                    Some(&t("Wider, more room-filling sound from the speakers: good for films and games.")),
                    spatial == Some(true),
                    c,
                    ctx.message(MainMsg::SetSpatialAudio(true)),
                ),
                choice_row(
                    &t("Stereo"),
                    Some(&t("Plain left and right, as recorded: good for music and calls.")),
                    spatial == Some(false),
                    c,
                    ctx.message(MainMsg::SetSpatialAudio(false)),
                ),
            ],
            c,
        )]
    }

    fn render_display(&self, ctx: &mut ViewContext<Self>, c: UiColors) -> Vec<View> {
        let d = &self.snap.display;
        let highest = d.info.as_ref().map(|i| i.highest_hz).unwrap_or(120);
        let cur_hz = d.info.as_ref().and_then(|i| i.current_hz);
        let mut rates = d
            .info
            .as_ref()
            .map(|i| i.available_hz.clone())
            .unwrap_or_default();
        if rates.is_empty() {
            rates = vec![highest, 60];
            rates.sort_unstable_by(|a, b| b.cmp(a));
            rates.dedup();
        }

        let mut rate_rows: Vec<View> = rates
            .iter()
            .map(|&hz| {
                let hzs = hz.to_string();
                let desc = if hz == highest && rates.len() > 1 {
                    Some(tf("The panel's fastest rate, {0} Hz: the smoothest motion.", &[&hzs]))
                } else if hz == 60 {
                    Some(t("Uses less battery and runs cooler."))
                } else {
                    None
                };
                choice_row(
                    &tf("{0} Hz", &[&hzs]),
                    desc.as_deref(),
                    !d.auto_rate && cur_hz == Some(hz),
                    c,
                    ctx.message(MainMsg::DisplayRateHz(Some(hz))),
                )
            })
            .collect();

        rate_rows.push(choice_row(
            &t("Auto: max on charger, 60 Hz on battery"),
            Some(&t("Follows the power source, and comes back after sleep.")),
            d.auto_rate,
            c,
            ctx.message(MainMsg::DisplayRateHz(None)),
        ));

        let mut out = vec![
            section_title(&t("Refresh rate")),
            grouped_card_with_dividers(rate_rows, c),
        ];

        if win32::is_hdr_active() {
            out.push(grouped_card(vec![info_row(
                Some("\u{E946}"),
                &t("Color modes: turn off HDR to use"),
                Some(&t("sRGB and P3 need SDR. Turn HDR off in Windows Settings > Display and the chosen mode returns by itself.")),
                None,
                c,
            )]));
        } else {
            let color_rows = vec![
                choice_row(
                    &t("Native"),
                    Some(&t("Everything the panel can show: the most vivid.")),
                    d.color_mode == "Native",
                    c,
                    ctx.message(MainMsg::ColorMode("Native")),
                ),
                choice_row(
                    "sRGB",
                    Some(&t("Calibrated sRGB: true colors for the web, photos and office work.")),
                    d.color_mode == "sRGB",
                    c,
                    ctx.message(MainMsg::ColorMode("sRGB")),
                ),
                choice_row(
                    "P3",
                    Some(&t("Calibrated Display P3: wide, true colors for photo and video work.")),
                    d.color_mode == "DisplayP3",
                    c,
                    ctx.message(MainMsg::ColorMode("DisplayP3")),
                ),
                choice_row(
                    "Adobe RGB",
                    Some(&t("Calibrated Adobe RGB, the space many photographers edit print work in. The panel covers about 96% of it.")),
                    d.color_mode == "AdobeRGB",
                    c,
                    ctx.message(MainMsg::ColorMode("AdobeRGB")),
                ),
                toggle_row(
                    None,
                    &t("Keep native white"),
                    Some(&t("Calibrated colors with the panel's own cool white instead of a warmer one. Off: standard D65 white, the most accurate.")),
                    d.native_white,
                    true,
                    c,
                    ctx.callback(MainMsg::ToggleNativeWhite),
                ),
            ];
            out.push(section_title(&t("Color mode")));
            if !d.color_supported {
                let mut rows = vec![info_row(
                    Some("\u{E946}"),
                    &t("Color calibration requires Intel graphics driver (Hybrid mode)."),
                    None,
                    None,
                    c,
                )];
                rows.extend(color_rows);
                out.push(dimmed_card(rows, false, c));
            } else {
                out.push(grouped_card_with_dividers(color_rows, c));
            }
        }

        // Screen tools: Black curtain, External-only display, DRR, ALS, Shadow boost, Custom ICC
        let mut screen_tools = vec![
            toggle_row(
                Some("\u{E7F4}"),
                &t("Windows Dynamic Refresh Rate (DRR)"),
                Some(&t("Lets Windows dynamically adjust refresh rate between 60 Hz and max Hz.")),
                d.drr_enabled,
                true,
                c,
                ctx.callback(MainMsg::ToggleDrr),
            ),
            toggle_row(
                Some("\u{E706}"),
                &t("Adaptive brightness (ALS)"),
                Some(&t("Adjusts screen brightness automatically using the ambient light sensor.")),
                self.snap.power_tuning.adaptive_brightness,
                true,
                c,
                ctx.callback(MainMsg::ToggleAdaptiveBrightness),
            ),
            action_row(
                Some("\u{E708}"),
                &t("Black curtain"),
                Some(&t("Turns screen black at 0% brightness without sleep. Press any key or click to exit.")),
                None,
                c,
                ctx.message(MainMsg::ShowBlackCurtain),
            ),
        ];
        if d.external_monitor_connected || d.external_only {
            screen_tools.push(toggle_row(
                Some("\u{E7F4}"),
                &t("External display only"),
                Some(&t("Turns off the built-in laptop panel while an external monitor is connected.")),
                d.external_only,
                true,
                c,
                ctx.callback(MainMsg::ToggleExternalOnly),
            ));
        }
        out.push(section_title(&t("Screen tools")));
        out.push(grouped_card_with_dividers(screen_tools, c));

        // Shooter Shadow Boost
        out.push(section_title(&t("Shadow boost")));
        out.push(grouped_card_with_dividers(
            vec![
                choice_row(
                    &t("Off"),
                    None,
                    d.shadow_boost == "off",
                    c,
                    ctx.message(MainMsg::ShadowBoost("off")),
                ),
                choice_row(
                    &t("Soft"),
                    Some(&t("Gently lifts dark areas in games without washing out bright highlights.")),
                    d.shadow_boost == "soft",
                    c,
                    ctx.message(MainMsg::ShadowBoost("soft")),
                ),
                choice_row(
                    &t("Strong"),
                    Some(&t("Stronger shadow visibility for dark shooters.")),
                    d.shadow_boost == "strong",
                    c,
                    ctx.message(MainMsg::ShadowBoost("strong")),
                ),
            ],
            c,
        ));

        // Per-User WCS .icc / .icm color profile (works on Intel/AMD/NVIDIA)
        let mut icc_rows = vec![action_row(
            Some("\u{E790}"),
            &t("Load .icc / .icm profile"),
            Some(&t("Applies a custom per-user Windows color profile on Intel, AMD or NVIDIA.")),
            d.custom_icc_name.as_deref(),
            c,
            ctx.message(MainMsg::PickIccProfile),
        )];
        if d.custom_icc_name.is_some() {
            icc_rows.push(action_row(
                Some("\u{E777}"),
                &t("Remove custom color profile"),
                None,
                None,
                c,
                ctx.message(MainMsg::ResetIccProfile),
            ));
        }
        out.push(section_title(&t("Custom ICC profile")));
        out.push(grouped_card_with_dividers(icc_rows, c));

        out
    }

    fn render_power_mode(&self, ctx: &mut ViewContext<Self>, c: UiColors) -> Vec<View> {
        let p = &self.snap.performance;
        let mut out = Vec::new();
        if p.honor_supported {
            out.push(section_title(&t("Performance mode (Fn+P)")));
            let mut perf_rows = vec![
                choice_row(
                    &t("Balanced§honor"),
                    Some(&t("Default balanced laptop power mode.")),
                    p.honor_mode == "Smart",
                    c,
                    ctx.message(MainMsg::PerfMode("Smart")),
                ),
                choice_row(
                    &t("Performance§honor"),
                    Some(&t("Unlocks higher power limits on AC power (requires 20% battery).")),
                    p.honor_mode == "Performance",
                    c,
                    ctx.message(MainMsg::PerfMode("Performance")),
                ),
            ];
            if p.hunter_supported {
                perf_rows.push(choice_row(
                    &t("Hunter"),
                    Some(&t("Maximum performance mode on models with 3 modes (Fn+P).")),
                    p.honor_mode == "Hunter",
                    c,
                    ctx.message(MainMsg::PerfMode("Hunter")),
                ));
            }
            out.push(grouped_card_with_dividers(perf_rows, c));

            if p.hunter_supported {
                let g = p.hunter_gear.clamp(1, 5);
                let mut gear_btns: Vec<View> = Vec::with_capacity(5);
                for tier in 1..=5u8 {
                    let lbl = format!("{tier}档");
                    // Use hand_btn_wide so Accent -> Default keys the button by style instead of
                    // hitting windows-reactor's SetStyle(None), which drops WinUI 3 rounded corners.
                    gear_btns.push(hand_btn_wide(
                        &lbl,
                        g == tier,
                        true,
                        56.0,
                        ctx.message(MainMsg::HunterGear(tier)),
                    ));
                }
                let gear_row = StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(8.0)
                    .margin(Thickness::new(18.0, 10.0, 18.0, 12.0))
                    .children(gear_btns);
                out.push(grouped_card_with_dividers(
                    vec![
                        info_row(
                            Some("\u{EC4A}"),
                            "狂战 5 档性能释放",
                            Some(crate::features::performance_mode::hunter_gear_label(g)),
                            Some(&format!("第 {g} / 5 档")),
                            c,
                        ),
                        gear_row.into(),
                    ],
                    c,
                ));
            }

            let ac_mode_label = match p.ac_preferred_mode.as_str() {
                "Hunter" => {
                    if p.hunter_supported {
                        format!("狂战 {} 档", p.hunter_gear.clamp(1, 5))
                    } else {
                        "狂战模式".into()
                    }
                }
                "Performance" => "高能模式".into(),
                _ => "智能模式".into(),
            };
            out.push(grouped_card(vec![toggle_row(
                Some("\u{E945}"),
                "插电自动恢复拔电前模式",
                Some(&format!(
                    "拔电时不覆盖当前记忆（{}），重新接通电源且电量 ≥ 20% 时自动切回",
                    ac_mode_label
                )),
                p.restore_on_ac,
                true,
                c,
                ctx.callback(MainMsg::TogglePerfRestoreOnAc),
            )]));

            let mode_block_reason = if !self.snap.power.plugged_in {
                Some(if p.hunter_supported {
                    t("Connect the charger to use Performance / Hunter mode.")
                } else {
                    t("Connect the charger to use Performance mode.")
                })
            } else if self.snap.power.percent.is_some_and(|pct| pct < 20) {
                Some(if p.hunter_supported {
                    t("Charge the battery above 20% to use Performance / Hunter mode.")
                } else {
                    t("Charge the battery above 20% to use Performance mode.")
                })
            } else if p.hunter_supported && self.snap.sensors.charger_watts.is_some_and(|w| w < 90)
            {
                Some(t("Connect the original high-wattage charger to use Hunter mode."))
            } else {
                None
            };
            if let Some(reason) = mode_block_reason {
                let hdr = if p.hunter_supported {
                    t("Why Hunter mode may be unavailable")
                } else {
                    t("Why Performance mode may be unavailable")
                };
                out.push(grouped_card(vec![info_row(
                    Some("\u{E7BA}"),
                    &hdr,
                    Some(&reason),
                    None,
                    c,
                )]));
            }
        }

        if let Some(win_cur) = &p.windows_mode {
            let hdr = if self.snap.power.plugged_in {
                t("Windows power mode (on AC)")
            } else {
                t("Windows power mode (on battery)")
            };
            out.push(section_title(&hdr));
            out.push(grouped_card_with_dividers(
                vec![
                    choice_row(
                        &t("Best power efficiency"),
                        Some(&t("Longest battery life, quiet and cool; apps may feel slower.")),
                        win_cur == "Efficiency",
                        c,
                        ctx.message(MainMsg::WinPowerMode("Efficiency")),
                    ),
                    choice_row(
                        &t("Balanced"),
                        Some(&t("Speed when needed, savings when not. Right for most of the time.")),
                        win_cur == "Balanced",
                        c,
                        ctx.message(MainMsg::WinPowerMode("Balanced")),
                    ),
                    choice_row(
                        &t("Best performance"),
                        Some(&t("Full speed for heavy work and games; uses more power and gets warmer.")),
                        win_cur == "Performance",
                        c,
                        ctx.message(MainMsg::WinPowerMode("Performance")),
                    ),
                ],
                c,
            ));
            let power_tip = t("Fn+P controls hardware power limits and fan curves in BIOS. The Windows mode adjusts how aggressively the OS boosts the CPU — stored separately for AC and battery.");
            out.push(grouped_card(vec![info_row(
                Some("\u{E82F}"),
                &power_tip,
                None,
                None,
                c,
            )]));
        }

        // CPU Turbo Boost (powrprof.dll)
        let cur_turbo = self.snap.power_tuning.turbo_mode.as_str();
        out.push(section_title(&t("CPU Turbo Boost")));
        out.push(grouped_card_with_dividers(
            vec![
                choice_row(
                    &t("Full"),
                    Some(&t("Unrestricted CPU boost clocks for maximum single-core speed.")),
                    cur_turbo == "full",
                    c,
                    ctx.message(MainMsg::CpuTurboMode("full")),
                ),
                choice_row(
                    &t("Gaming (≤ 3.6 GHz)"),
                    Some(&t("Caps peak CPU frequency to cut heat and fan noise without hurting game smoothness.")),
                    cur_turbo == "gaming",
                    c,
                    ctx.message(MainMsg::CpuTurboMode("gaming")),
                ),
                choice_row(
                    &t("Efficient"),
                    Some(&t("Boosts only when needed for cooler, quieter everyday use.")),
                    cur_turbo == "efficient",
                    c,
                    ctx.message(MainMsg::CpuTurboMode("efficient")),
                ),
                choice_row(
                    &t("Off"),
                    Some(&t("Disables CPU Turbo Boost for lowest temperatures and longest battery life.")),
                    cur_turbo == "off",
                    c,
                    ctx.message(MainMsg::CpuTurboMode("off")),
                ),
            ],
            c,
        ));

        // Integrated GPU (iGPU) power mode & BIOS Power Unlock
        let cur_igpu = self.snap.power_tuning.igpu_mode.as_str();
        out.push(section_title(&t("Integrated GPU (iGPU) power")));
        out.push(grouped_card_with_dividers(
            vec![
                choice_row(
                    &t("Max battery"),
                    Some(&t("Keeps Intel/AMD integrated graphics in power-saving mode.")),
                    cur_igpu == "battery",
                    c,
                    ctx.message(MainMsg::IgpuMode("battery")),
                ),
                choice_row(
                    &t("Balanced"),
                    None,
                    cur_igpu == "balanced",
                    c,
                    ctx.message(MainMsg::IgpuMode("balanced")),
                ),
                choice_row(
                    &t("Max performance"),
                    Some(&t("Prioritizes iGPU clocks for smoother UI and light gaming.")),
                    cur_igpu == "performance",
                    c,
                    ctx.message(MainMsg::IgpuMode("performance")),
                ),
            ],
            c,
        ));
        if self.snap.bios_wmi_available {
            out.push(grouped_card(vec![toggle_row(
                Some("\u{E945}"),
                &t("BIOS Power Unlock"),
                Some(&t("Unlocks extended BIOS power limits (0x04 0x0F) on supported models.")),
                self.snap.power_unlock_enabled,
                true,
                c,
                ctx.callback(MainMsg::TogglePowerUnlock),
            )]));
        }

        // Game Mode shortcut card (full page lives under left sidebar "游戏模式")
        let ap = &self.snap.app_profiles;
        let ap_status = if !ap.enabled {
            "未开启".to_string()
        } else if let Some(ref active) = ap.active_exe {
            format!("已激活：{active}")
        } else {
            format!("{} 条白名单", ap.rules.len())
        };
        out.push(section_title("游戏模式与顶部监控"));
        out.push(grouped_card(vec![action_row(
            Some("\u{E7FC}"),
            "游戏模式与顶部状态吸附",
            Some("默认切狂战模式（可选跟随默认或自选 1–5 档）、白名单与 ETW 挂载管理、进入进程历史记录。"),
            Some(&ap_status),
            c,
            ctx.message(MainMsg::Navigate(Some("game_mode".into()))),
        )]));

        out
    }

    fn render_cooling(&self, ctx: &mut ViewContext<Self>, c: UiColors) -> Vec<View> {
        let cs = &self.snap.cooling;
        let sens = &self.snap.sensors;

        let cpu_val = match (sens.cpu_temp_c, sens.fan1_rpm) {
            (Some(tc), Some(rpm)) => format!("{tc}°C · {rpm} rpm"),
            (Some(tc), None) => format!("{tc}°C"),
            (None, Some(rpm)) => format!("{rpm} rpm"),
            (None, None) => "—".into(),
        };
        let gpu_val = if is_dgpu_inactive(&sens.dgpu_power_state) {
            match sens.fan2_rpm {
                Some(rpm) => format!("{} · {rpm} rpm", t("Sleeping")),
                None => t("Sleeping"),
            }
        } else {
            match (sens.gpu_temp_c, sens.fan2_rpm) {
                (Some(tc), Some(rpm)) => format!("{tc}°C · {rpm} rpm"),
                (Some(tc), None) => format!("{tc}°C"),
                (None, Some(rpm)) => format!("{rpm} rpm"),
                (None, None) => "—".into(),
            }
        };

        let mut fan_rows = vec![toggle_row(
            Some("\u{E945}"),
            &t("Turbo fan"),
            Some(&t("Runs both fans at full speed immediately for maximum cooling.")),
            cs.fan_full,
            cs.supported,
            c,
            ctx.callback(MainMsg::ToggleFanFull),
        )];
        if cs.fan_clean_supported {
            fan_rows.push(toggle_row(
                Some("\u{E74D}"),
                &t("Fan dust cleaning"),
                Some(&t("Reverses / pulses fans at high speed to clear dust from the heatsink.")),
                cs.fan_clean_active,
                true,
                c,
                ctx.callback(MainMsg::ToggleFanClean),
            ));
        }

        let mut out = vec![
            grouped_card_with_dividers(
                vec![
                    info_row(Some("\u{E950}"), "CPU", None, Some(&cpu_val), c),
                    info_row(Some("\u{F211}"), "GPU", None, Some(&gpu_val), c),
                ],
                c,
            ),
            dimmed_card(fan_rows, cs.supported || cs.fan_clean_supported, c),
        ];

        if cs.custom_curve_supported {
            out.push(section_title(&t("Custom fan curve")));
            let mut curve_rows = vec![toggle_row(
                Some("\u{E9D9}"),
                &t("Use custom fan curve"),
                Some(&t("Overrides the BIOS fan table with your own temperature-to-speed curve.")),
                cs.custom_curve_enabled,
                !cs.fan_full,
                c,
                ctx.callback(MainMsg::ToggleCustomCurve),
            )];

            let preset_btns = StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(8.0)
                .margin(Thickness::new(18.0, 12.0, 18.0, 12.0))
                .children((
                    hand_btn_wide(
                        &t("Quiet"),
                        cs.curve_preset == "quiet",
                        true,
                        0.0,
                        ctx.message(MainMsg::FanPreset("quiet")),
                    ),
                    hand_btn_wide(
                        &t("Factory"),
                        cs.curve_preset == "default",
                        true,
                        0.0,
                        ctx.message(MainMsg::FanPreset("default")),
                    ),
                    hand_btn_wide(
                        &t("Cool"),
                        cs.curve_preset == "cool",
                        true,
                        0.0,
                        ctx.message(MainMsg::FanPreset("cool")),
                    ),
                ));
            curve_rows.push(preset_btns.into());
            out.push(grouped_card_with_dividers(curve_rows, c));

            let mut pt_rows = Vec::with_capacity(5);
            for pair in (0..10).collect::<Vec<_>>().chunks(2) {
                let cells: Vec<View> = pair
                    .iter()
                    .enumerate()
                    .map(|(col, &idx)| {
                        let temp_c = crate::features::cooling::CURVE_TEMPS_C[idx];
                        let min_p = crate::features::cooling::MIN_CURVE[idx];
                        let cur_p = cs.curve_cpu[idx];
                        let down_val = cur_p.saturating_sub(5).max(min_p);
                        let up_val = cur_p.saturating_add(5).min(100);
                        let label = format!("{temp_c}°C");
                        let sub = tf("Min {0}%", &[&min_p.to_string()]);
                        let val_str = format!("{cur_p}%");
                        Border::new()
                            .grid_column(col as i32)
                            .content(stepper_row(
                                &label,
                                Some(&sub),
                                &val_str,
                                cur_p > min_p,
                                cur_p < 100,
                                c,
                                ctx.message(MainMsg::FanCurvePoint {
                                    idx,
                                    value: down_val,
                                }),
                                ctx.message(MainMsg::FanCurvePoint { idx, value: up_val }),
                            ))
                            .into()
                    })
                    .collect();
                pt_rows.push(
                    Grid::new()
                        .columns([GridLength::Star(1.0), GridLength::Star(1.0)])
                        .column_spacing(8.0)
                        .children(cells)
                        .into(),
                );
            }
            out.push(grouped_card_with_dividers(pt_rows, c));
        }

        // Fan Noise Diagnostics
        let diag_btn = if self.fan_diag_loading {
            t("Scanning…")
        } else {
            t("Run")
        };
        let mut diag_rows = vec![action_row(
            Some("\u{E9D9}"),
            &t("Analyze fan noise"),
            Some(&t("Checks dGPU sleep state, CPU min state, PCIe ASPM, and background load.")),
            Some(&diag_btn),
            c,
            ctx.message(MainMsg::RunFanDiagnostics),
        )];
        if let Some(ref rep) = self.fan_diag_report {
            for f in &rep.findings {
                let icon = if f.severity == "warning" {
                    "\u{E7BA}"
                } else {
                    "\u{E73E}"
                };
                if let Some(ref fix_id) = f.fix_id {
                    diag_rows.push(action_row(
                        Some(icon),
                        &f.title,
                        Some(&f.detail),
                        Some(&t("Fix")),
                        c,
                        ctx.message(MainMsg::ApplyFanDiagFix(fix_id.clone())),
                    ));
                } else {
                    diag_rows.push(info_row(
                        Some(icon),
                        &f.title,
                        Some(&f.detail),
                        None,
                        c,
                    ));
                }
            }
        }
        out.push(section_title(&t("Fan noise diagnostics")));
        out.push(grouped_card_with_dividers(diag_rows, c));

        out
    }

    fn render_gpu(&self, ctx: &mut ViewContext<Self>, c: UiColors) -> Vec<View> {
        let g = &self.snap.gpu_mux;
        let cur = g.effective_mode.as_str();

        let state_val = if self.gpu_switching {
            t("Switching graphics mode…")
        } else if g.bios_setup == Some(crate::features::gpu_mux::BIOS_DISCRETE) {
            t("Discrete GPU only")
        } else if g.runtime_state == Some(0) {
            t("Discrete GPU off (iGPU only)")
        } else {
            t("Discrete GPU active")
        };

        let mut gpu_sub_parts = vec![self.snap.specs.gpu_name.clone()];
        if g.is_dgpu_active() {
            let mut tel_parts = Vec::new();
            if let Some(tc) = self.snap.sensors.gpu_temp_c {
                tel_parts.push(format!("{tc}°C"));
            }
            if let Some(pw) = self.snap.sensors.gpu_power_w {
                let ps = format!("{pw:.1}");
                tel_parts.push(tf("{0:0.0} W", &[&ps]));
            }
            if let Some(clk) = self.snap.sensors.gpu_clock_mhz {
                tel_parts.push(format!("{clk} MHz"));
            }
            if !tel_parts.is_empty() {
                gpu_sub_parts.push(tel_parts.join(" · "));
            }
        }
        let gpu_sub = gpu_sub_parts.join(" — ");

        let mut out = Vec::new();
        if g.supported {
            out.push(grouped_card(vec![info_row(
                Some("\u{E7F4}"),
                &t("Current GPU state"),
                Some(&gpu_sub),
                Some(&state_val),
                c,
            )]));

            if self.gpu_switching {
                out.push(ProgressBar::new().is_indeterminate(true).into());
            }

            if self.gpu_reboot_needed {
                out.push(grouped_card(vec![button_row(
                    &t("Restart required"),
                    Some(&t("Restart your laptop to apply the graphics mode.")),
                    &t("Restart now"),
                    true,
                    c,
                    ctx.message(MainMsg::RebootNow),
                )]));
            }

            out.push(grouped_card_with_dividers(
                vec![
                    choice_row(
                        &t("Dual GPU mode"),
                        Some(&t("Balance between performance and battery life. Switches dynamically without reboot.")),
                        cur == "Hybrid",
                        c,
                        ctx.message(MainMsg::GpuMode("Hybrid")),
                    ),
                    choice_row(
                        &t("Smart GPU mode"),
                        Some(&t("Automatically turns off the discrete GPU on battery and enables it on AC power.")),
                        cur == "Smart",
                        c,
                        ctx.message(MainMsg::GpuMode("Smart")),
                    ),
                    choice_row(
                        &t("Integrated GPU only"),
                        Some(&t("Disables the discrete GPU for maximum battery life without reboot.")),
                        cur == "Integrated",
                        c,
                        ctx.message(MainMsg::GpuMode("Integrated")),
                    ),
                    choice_row(
                        &t("Discrete GPU only"),
                        Some(&t("Maximum performance for games and heavy workloads. Requires a restart.")),
                        cur == "Discrete",
                        c,
                        ctx.message(MainMsg::GpuMode("Discrete")),
                    ),
                ],
                c,
            ));
        }

        let oc = &self.snap.gpu_oc;
        if !oc.nvapi_supported {
            return out;
        }
        // NVIDIA overclock — editable offline when "Apply in Game Mode" is checked
        let oc_ok = g.is_dgpu_active();
        let oc_editable = oc_ok || oc.apply_on_game_mode;
        let oc_busy = self.gpu_oc_in_flight;
        out.push(section_title(&t("NVIDIA overclock")));
        let saved_core = oc.core_offset_mhz;
        let saved_mem = oc.mem_offset_mhz;
        let (core, mem) = self
            .gpu_oc_draft
            .value()
            .map(|g| (g.core, g.memory))
            .unwrap_or((saved_core, saved_mem));
        let draft_dirty = self.gpu_oc_draft.is_dirty();
        let core_str = format!("+{core} MHz");
        let mem_str = format!("+{mem} MHz");
        let core_sub = if draft_dirty && core != saved_core {
            format!("范围 0 至 +200 MHz（步进 25 MHz） · 当前已保存 +{saved_core} MHz")
        } else {
            t("Range 0 to +200 MHz (step 25 MHz).")
        };
        let mem_sub = if draft_dirty && mem != saved_mem {
            format!("范围 0 至 +500 MHz（步进 50 MHz） · 当前已保存 +{saved_mem} MHz")
        } else {
            t("Range 0 to +500 MHz (step 50 MHz).")
        };
        let apply_title = if oc.apply_on_game_mode {
            "保存游戏模式超频参数"
        } else {
            "应用超频"
        };
        let apply_btn = if oc.apply_on_game_mode {
            "保存参数"
        } else {
            "应用超频"
        };
        let apply_sub = if oc_busy {
            "正在下发超频参数…".to_string()
        } else if oc.apply_on_game_mode {
            if draft_dirty {
                format!(
                    "待保存：核心 +{core} MHz · 显存 +{mem} MHz（进入游戏模式自动应用，退出恢复默频）"
                )
            } else {
                format!(
                    "已保存游戏模式配置：核心 +{saved_core} MHz · 显存 +{saved_mem} MHz（桌面保持默频）"
                )
            }
        } else if draft_dirty {
            format!(
                "待应用：核心 +{core} MHz · 显存 +{mem} MHz（已保存 +{saved_core} / +{saved_mem}）"
            )
        } else {
            format!("当前已应用并保存：核心 +{saved_core} MHz · 显存 +{saved_mem} MHz")
        };
        let mut oc_rows = Vec::new();
        if !oc_ok && !oc.apply_on_game_mode {
            let reason = if !oc.nvapi_supported {
                t("Not supported on this GPU.")
            } else {
                t("Enable the discrete GPU to adjust overclocking.")
            };
            oc_rows.push(info_row(Some("\u{E946}"), &reason, None, None, c));
        }
        let oc_mode_row: View = Border::new()
            .padding(Thickness::new(18.0, 12.0, 18.0, 12.0))
            .content(
                StackPanel::new().spacing(10.0).children((
                    TextBlock::new()
                        .text("自动应用时机")
                        .font_size(14.0)
                        .font_weight(FontWeight::SEMI_BOLD),
                    Border::new()
                        .pointer_cursor(InputSystemCursorShape::Hand)
                        .content(
                            CheckBox::new()
                                .is_checked(Some(oc.apply_on_game_mode))
                                .is_enabled(oc.nvapi_supported && !oc_busy)
                                .content(
                                    StackPanel::new().spacing(2.0).children((
                                        TextBlock::new()
                                            .text("仅在游戏模式时应用超频")
                                            .font_size(14.0),
                                        TextBlock::new()
                                            .text("游戏模式启动时自动下发核心/显存偏移，退出游戏自动恢复默频（桌面更凉更省电）")
                                            .font_size(12.0)
                                            .foreground(c.secondary)
                                            .text_wrapping(TextWrapping::Wrap),
                                    )),
                                )
                                .on_is_checked_changed(ctx.callback(|val: Option<bool>| {
                                    MainMsg::ToggleGpuOcGameMode(val == Some(true))
                                })),
                        ),
                    Border::new()
                        .pointer_cursor(InputSystemCursorShape::Hand)
                        .content(
                            CheckBox::new()
                                .is_checked(Some(oc.apply_on_boot))
                                .is_enabled(oc.nvapi_supported && !oc_busy)
                                .content(
                                    StackPanel::new().spacing(2.0).children((
                                        TextBlock::new()
                                            .text(t("Apply overclock on startup"))
                                            .font_size(14.0),
                                        TextBlock::new()
                                            .text("开机及休眠唤醒后持续保持上方超频偏移（与游戏模式按需超频互斥）")
                                            .font_size(12.0)
                                            .foreground(c.secondary)
                                            .text_wrapping(TextWrapping::Wrap),
                                    )),
                                )
                                .on_is_checked_changed(ctx.callback(|val: Option<bool>| {
                                    MainMsg::ToggleGpuOcBoot(val == Some(true))
                                })),
                        ),
                )),
            )
            .into();
        oc_rows.extend([
            stepper_row(
                &t("Core clock offset"),
                Some(&core_sub),
                &core_str,
                oc_editable && !oc_busy && core > crate::features::gpu_oc::CORE_MIN_MHZ,
                oc_editable && !oc_busy && core < crate::features::gpu_oc::CORE_MAX_MHZ,
                c,
                ctx.message(MainMsg::GpuOcDraft {
                    core: (core - 25).max(0),
                    mem,
                }),
                ctx.message(MainMsg::GpuOcDraft {
                    core: (core + 25).min(crate::features::gpu_oc::CORE_MAX_MHZ),
                    mem,
                }),
            ),
            stepper_row(
                &t("Memory clock offset"),
                Some(&mem_sub),
                &mem_str,
                oc_editable && !oc_busy && mem > crate::features::gpu_oc::MEM_MIN_MHZ,
                oc_editable && !oc_busy && mem < crate::features::gpu_oc::MEM_MAX_MHZ,
                c,
                ctx.message(MainMsg::GpuOcDraft {
                    core,
                    mem: (mem - 50).max(0),
                }),
                ctx.message(MainMsg::GpuOcDraft {
                    core,
                    mem: (mem + 50).min(crate::features::gpu_oc::MEM_MAX_MHZ),
                }),
            ),
            button_row(
                apply_title,
                Some(&apply_sub),
                apply_btn,
                oc_editable && !oc_busy,
                c,
                ctx.message(MainMsg::GpuOcApply),
            ),
            button_row(
                "回滚到原厂预设",
                Some("+150 MHz 核心 · +300 MHz 显存"),
                "原厂预设",
                oc_editable && !oc_busy && !(saved_core == 150 && saved_mem == 300 && !draft_dirty),
                c,
                ctx.message(MainMsg::GpuOcClocks {
                    core: 150,
                    mem: 300,
                }),
            ),
            button_row(
                &t("Reset overclock"),
                Some(&t("Restore stock GPU clocks (0 / 0).")),
                &t("Reset"),
                oc_editable && !oc_busy && (saved_core != 0 || saved_mem != 0 || draft_dirty),
                c,
                ctx.message(MainMsg::GpuOcClocks { core: 0, mem: 0 }),
            ),
            oc_mode_row,
        ]);
        out.push(dimmed_card(oc_rows, oc_editable, c));

        // Power & thermal limits — dimmed when unsupported or dGPU is off
        let pwr_ok = oc.power_limits_supported && g.is_dgpu_active();
        out.push(section_title(&t("Power & thermal limits")));
        let tgp = oc.max_tgp_w;
        let temp = oc.max_temp_c;
        let cpu = oc.cpu_wattage_w;
        let tgp_str = format!("{tgp} W");
        let temp_str = format!("{temp}°C");
        let cpu_str = format!("{cpu} W");
        let mut pwr_rows = Vec::new();
        if !pwr_ok {
            let reason = if !oc.power_limits_supported {
                t("Not supported by this laptop's BIOS.")
            } else {
                t("Enable the discrete GPU to adjust power limits.")
            };
            pwr_rows.push(info_row(Some("\u{E946}"), &reason, None, None, c));
        }
        pwr_rows.extend([
            stepper_row(
                &t("Max GPU power (TGP)"),
                Some(&t("Range 60 to 115 W (step 5 W).")),
                &tgp_str,
                pwr_ok && tgp > crate::features::gpu_oc::TGP_MIN_W,
                pwr_ok && tgp < crate::features::gpu_oc::TGP_MAX_W,
                c,
                ctx.message(MainMsg::GpuPowerLimits {
                    tgp: tgp.saturating_sub(5).max(crate::features::gpu_oc::TGP_MIN_W),
                    temp,
                    cpu,
                }),
                ctx.message(MainMsg::GpuPowerLimits {
                    tgp: (tgp + 5).min(crate::features::gpu_oc::TGP_MAX_W),
                    temp,
                    cpu,
                }),
            ),
            stepper_row(
                &t("GPU temperature limit"),
                Some(&t("Range 75 to 87°C.")),
                &temp_str,
                pwr_ok && temp > crate::features::gpu_oc::TEMP_MIN_C,
                pwr_ok && temp < crate::features::gpu_oc::TEMP_MAX_C,
                c,
                ctx.message(MainMsg::GpuPowerLimits {
                    tgp,
                    temp: temp.saturating_sub(1).max(crate::features::gpu_oc::TEMP_MIN_C),
                    cpu,
                }),
                ctx.message(MainMsg::GpuPowerLimits {
                    tgp,
                    temp: (temp + 1).min(crate::features::gpu_oc::TEMP_MAX_C),
                    cpu,
                }),
            ),
            stepper_row(
                &t("CPU power limit"),
                Some(&t("Range 30 to 160 W (step 5 W).")),
                &cpu_str,
                pwr_ok && cpu > crate::features::gpu_oc::CPU_MIN_W,
                pwr_ok && cpu < crate::features::gpu_oc::CPU_MAX_W,
                c,
                ctx.message(MainMsg::GpuPowerLimits {
                    tgp,
                    temp,
                    cpu: cpu.saturating_sub(5).max(crate::features::gpu_oc::CPU_MIN_W),
                }),
                ctx.message(MainMsg::GpuPowerLimits {
                    tgp,
                    temp,
                    cpu: (cpu + 5).min(crate::features::gpu_oc::CPU_MAX_W),
                }),
            ),
        ]);
        out.push(dimmed_card(pwr_rows, pwr_ok, c));

        // NVIDIA driver settings (Global FPS limit + Power management mode)
        out.push(section_title(&t("NVIDIA driver settings")));
        let choices = crate::features::gpu_oc::FPS_LIMIT_CHOICES;
        let cur_fps = oc.fps_limit;
        let fps_idx = choices
            .iter()
            .position(|&v| v == cur_fps)
            .unwrap_or(0);
        let fps_label = if cur_fps == 0 {
            t("Off")
        } else {
            format!("{cur_fps} FPS")
        };
        let dec_fps = if fps_idx > 0 {
            choices[fps_idx - 1]
        } else {
            0
        };
        let inc_fps = if fps_idx + 1 < choices.len() {
            choices[fps_idx + 1]
        } else {
            *choices.last().unwrap_or(&240)
        };
        let mut drv_rows = Vec::new();
        if !oc_ok {
            let reason = if !oc.nvapi_supported {
                t("Not supported on this GPU.")
            } else {
                t("Enable the discrete GPU to change NVIDIA driver settings.")
            };
            drv_rows.push(info_row(Some("\u{E946}"), &reason, None, None, c));
        }
        drv_rows.extend([
            stepper_row(
                &t("Global FPS limit"),
                Some(&t("Caps frame rate in games and menus to reduce heat and noise.")),
                &fps_label,
                oc_ok && fps_idx > 0,
                oc_ok && fps_idx + 1 < choices.len(),
                c,
                ctx.message(MainMsg::NvFpsLimit(dec_fps)),
                ctx.message(MainMsg::NvFpsLimit(inc_fps)),
            ),
            choice_row(
                &t("NVIDIA power: Optimal"),
                Some(&t("Saves power on desktop and boosts automatically in games.")),
                oc.nv_power_mode != "max",
                c,
                ctx.message(MainMsg::NvPowerMode("optimal")),
            ),
            choice_row(
                &t("NVIDIA power: Maximum performance"),
                Some(&t("Keeps GPU clocks high for lowest latency in games.")),
                oc.nv_power_mode == "max",
                c,
                ctx.message(MainMsg::NvPowerMode("max")),
            ),
        ]);
        out.push(dimmed_card(drv_rows, oc_ok, c));

        out
    }

    fn render_drivers(&self, ctx: &mut ViewContext<Self>, c: UiColors) -> Vec<View> {
        let status_sub = format!(
            "{} · BIOS {}",
            self.driver_profile.product_name, self.driver_profile.bios_version
        );

        let mut out = if crate::hardware::vendor::LaptopVendor::detect().is_huawei() {
            vec![grouped_card_with_dividers(
                vec![
                    info_row(
                        Some("\u{E7F8}"),
                        &t("HUAWEI drivers & BIOS"),
                        Some(&status_sub),
                        None,
                        c,
                    ),
                    action_row(
                        Some("\u{E774}"),
                        &t("Open HUAWEI Support"),
                        Some(&t("Download official MateBook drivers and BIOS from HUAWEI Support.")),
                        Some(&t("Open website")),
                        c,
                        ctx.message(MainMsg::OpenPath(drivers::huawei_support_url())),
                    ),
                ],
                c,
            )]
        } else {
            let status_title = if self.drivers_loading {
                t("Checking for updates…")
            } else if let Some(cat) = &self.driver_catalog {
                let n = cat.packages.len();
                if n == 0 {
                    t("Everything is up to date")
                } else if n == 1 {
                    t("1 update available")
                } else {
                    let ns = n.to_string();
                    tf("{0} updates available", &[&ns])
                }
            } else {
                t("Reading installed drivers…")
            };

            let top_row = if self.drivers_loading {
                info_row(Some("\u{E895}"), &status_title, Some(&status_sub), None, c)
            } else {
                action_row(
                    Some("\u{E73E}"),
                    &status_title,
                    Some(&status_sub),
                    Some(&t("Check again")),
                    c,
                    ctx.message(MainMsg::LoadDrivers),
                )
            };

            let privacy_row = info_row(
                Some("\u{E72E}"),
                &t("What the check sends to manufacturer"),
                Some(&t("Laptop model, BIOS and driver versions, Windows version and language. No serial number or personal data.")),
                None,
                c,
            );

            let mut v = vec![grouped_card_with_dividers(vec![top_row, privacy_row], c)];

            if self.drivers_loading {
                v.push(ProgressBar::new().is_indeterminate(true).into());
            }

            if let Some(cancel) = &self.driver_download_cancel {
                let cancelling = cancel.load(Ordering::Acquire);
                let status_title = if cancelling { t("Cancelling download…") } else { t("Downloading…") };
                v.push(grouped_card_with_dividers(vec![if cancelling {
                    info_row(None, &status_title, None, None, c)
                } else {
                    action_row(None, &status_title, None, Some(&t("Cancel")), c,
                        ctx.message(MainMsg::CancelDriverDownload))
                }], c));
                v.push(ProgressBar::new().is_indeterminate(true).into());
            }

            if let Some(cat) = &self.driver_catalog {
                if !cat.packages.is_empty() {
                    v.push(section_title(&t("Updates available")));
                    let rows: Vec<View> = cat
                        .packages
                        .iter()
                        .take(30)
                        .map(|pkg| {
                            let is_zip = pkg.download_url.split(['?', '#']).next()
                                .is_some_and(|path| path.to_ascii_lowercase().ends_with(".zip"));
                            let sub = if is_zip {
                                format!("{} · {} · {}", pkg.category, pkg.version, t("ZIP: no Authenticode verification"))
                            } else { format!("{} · {}", pkg.category, pkg.version) };
                            if self.driver_download_cancel.is_some() {
                                return info_row(None, &pkg.title, Some(&sub), None, c);
                            }
                            action_row(
                                None,
                                &pkg.title,
                                Some(&sub),
                                Some(&t("Get")),
                                c,
                                ctx.message(MainMsg::DownloadDriver {
                                    url: pkg.download_url.clone(),
                                    title: pkg.title.clone(),
                                }),
                            )
                        })
                        .collect();
                    v.push(grouped_card_with_dividers(rows, c));
                }
            }
            v
        };

        out.push(section_title(&t("Backup for a clean reinstall")));
        let backup_card: View = match drivers::backup_status() {
            drivers::DriverBackupStatus::Running {
                exported,
                total,
                current_name,
                eta_seconds: _,
            } => {
                let determinate = total > 0 && exported > 0;
                let pct = if determinate {
                    ((exported as f64 / total as f64) * 100.0).clamp(0.0, 100.0)
                } else {
                    0.0
                };
                let pct_label = if determinate {
                    format!("{}%", pct.round() as u32)
                } else {
                    String::new()
                };

                let detail = if !determinate {
                    t("Preparing driver list…")
                } else {
                    let e_s = exported.to_string();
                    let t_s = total.to_string();
                    let mut parts = vec![tf("{0} of {1}", &[&e_s, &t_s])];
                    if !current_name.is_empty() {
                        parts.push(current_name);
                    }
                    parts.join(" · ")
                };

                let header = Grid::new()
                    .columns([GridLength::Auto, GridLength::Star(1.0), GridLength::Auto])
                    .column_spacing(12.0)
                    .children((
                        ProgressRing::new()
                            .width(18.0)
                            .height(18.0)
                            .is_active(true)
                            .is_indeterminate(true)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(0),
                        TextBlock::new()
                            .text(t("Backing up drivers…"))
                            .font_size(14.0)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(1),
                        TextBlock::new()
                            .text(pct_label)
                            .font_size(13.0)
                            .foreground(c.secondary)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(2),
                    ));

                let bar: ProgressBar = if determinate {
                    ProgressBar::new()
                        .minimum(0.0)
                        .maximum(100.0)
                        .value(pct)
                        .is_indeterminate(false)
                } else {
                    ProgressBar::new().is_indeterminate(true)
                };

                let content = StackPanel::new()
                    .spacing(10.0)
                    .margin(Thickness::new(18.0, 14.0, 18.0, 14.0))
                    .children((
                        header,
                        bar,
                        TextBlock::new()
                            .text(detail)
                            .font_size(12.0)
                            .foreground(c.secondary)
                            .text_wrapping(TextWrapping::Wrap),
                    ));
                grouped_card(vec![content.into()])
            }
            drivers::DriverBackupStatus::Done { dir, exported } => {
                let count_s = exported.to_string();
                let title = tf("Drivers backed up ({0})", &[&count_s]);
                grouped_card_with_dividers(
                    vec![
                        action_row(
                            Some("\u{E73E}"),
                            &title,
                            Some(&dir),
                            Some(&t("Open folder")),
                            c,
                            ctx.message(MainMsg::OpenPath(dir.clone())),
                        ),
                        action_row(
                            Some("\u{E896}"),
                            &t("Back up drivers"),
                            Some(&t("Exports all installed third-party drivers to a backup folder.")),
                            Some(&t("Back up again")),
                            c,
                            ctx.message(MainMsg::BackupDrivers),
                        ),
                        action_row(
                            Some("\u{E898}"),
                            &t("Restore drivers"),
                            Some(&t("Installs backed-up drivers from a folder.")),
                            None,
                            c,
                            ctx.message(MainMsg::RestoreDrivers),
                        ),
                    ],
                    c,
                )
            }
            drivers::DriverBackupStatus::Error(err) => grouped_card_with_dividers(
                vec![
                    info_row(
                        Some("\u{E7BA}"),
                        &t("Driver backup failed"),
                        Some(&err),
                        None,
                        c,
                    ),
                    action_row(
                        Some("\u{E896}"),
                        &t("Back up drivers"),
                        Some(&t("Exports all installed third-party drivers to a backup folder.")),
                        Some(&t("Back up again")),
                        c,
                        ctx.message(MainMsg::BackupDrivers),
                    ),
                    action_row(
                        Some("\u{E898}"),
                        &t("Restore drivers"),
                        Some(&t("Installs backed-up drivers from a folder.")),
                        None,
                        c,
                        ctx.message(MainMsg::RestoreDrivers),
                    ),
                ],
                c,
            ),
            drivers::DriverBackupStatus::Idle => grouped_card_with_dividers(
                vec![
                    action_row(
                        Some("\u{E896}"),
                        &t("Back up drivers"),
                        Some(&t("Exports all installed third-party drivers to a backup folder.")),
                        None,
                        c,
                        ctx.message(MainMsg::BackupDrivers),
                    ),
                    action_row(
                        Some("\u{E898}"),
                        &t("Restore drivers"),
                        Some(&t("Installs backed-up drivers from a folder.")),
                        None,
                        c,
                        ctx.message(MainMsg::RestoreDrivers),
                    ),
                ],
                c,
            ),
        };
        out.push(backup_card);
        out
    }

    fn render_system(&self, ctx: &mut ViewContext<Self>, c: UiColors) -> Vec<View> {
        let s = &self.snap;
        if self.tray_customize_open {
            return self.render_tray_customize(ctx, c);
        }
        let mut out = Vec::new();

        // Device section (Touchscreen + Camera)
        let mut device_rows = Vec::new();
        if s.touchscreen_supported {
            device_rows.push(toggle_row(
                None,
                &t("Touchscreen"),
                Some(&t("Turn the touchscreen on or off.")),
                !s.touchscreen_off,
                true,
                c,
                ctx.callback(MainMsg::ToggleTouchscreen),
            ));
        }
        device_rows.push(toggle_row(
            None,
            &t("Camera"),
            None,
            !s.camera_off,
            true,
            c,
            ctx.callback(MainMsg::ToggleCamera),
        ));
        if let Some(mic_muted) = s.mic_muted {
            device_rows.push(toggle_row(
                None,
                &t("Microphone"),
                None,
                !mic_muted,
                true,
                c,
                ctx.callback(MainMsg::ToggleMic),
            ));
        }
        device_rows.push(toggle_row(
            None,
            &t("Touchpad"),
            None,
            s.touchpad_enabled,
            true,
            c,
            ctx.callback(MainMsg::ToggleTouchpadEnabled),
        ));
        device_rows.push(toggle_row(
            None,
            &t("Disable touchpad when mouse is connected"),
            None,
            s.touchpad_disable_with_mouse,
            true,
            c,
            ctx.callback(MainMsg::ToggleTouchpadMouse),
        ));
        if let Some(wifi_on) = s.wifi_enabled {
            device_rows.push(toggle_row(
                None,
                &t("Wi-Fi"),
                Some(&t("Turns the laptop's wireless network adapter on or off.")),
                wifi_on,
                true,
                c,
                ctx.callback(MainMsg::ToggleWifi),
            ));
        }
        if s.lid_power_on_supported {
            device_rows.push(toggle_row(
                None,
                &t("Power on when opening lid"),
                Some(&t("Hardware BIOS setting (GPLO/SPLO): turns the laptop on automatically when you open the lid.")),
                s.lid_power_on_enabled,
                true,
                c,
                ctx.callback(MainMsg::ToggleLidPowerOn),
            ));
        }
        device_rows.push(toggle_row(
            None,
            &t("On-screen popups (OSD)"),
            Some(&t("Show floating pill notifications for hotkeys, power and device toggles.")),
            s.osd_enabled,
            true,
            c,
            ctx.callback(MainMsg::ToggleOsdEnabled),
        ));
        device_rows.push(toggle_row(
            None,
            &t("Core Isolation (VBS)"),
            Some(&t("Turning VBS off can boost gaming FPS by 5–10%. Requires a restart.")),
            s.vbs_enabled,
            true,
            c,
            ctx.callback(MainMsg::ToggleVbs),
        ));
        if !device_rows.is_empty() {
            out.push(section_title(&t("Device")));
            out.push(grouped_card_with_dividers(device_rows, c));
        }

        // Memory trim tier section
        let cur_tier = s.app.ram_trim_tier;
        let mem_cur_desc = if s.sensors.mem_total_gb > 0.1 {
            format!(
                "当前占用 {}%（{:.1}/{:.1} GiB）· 默认 {}",
                s.sensors.mem_load_pct.unwrap_or(0),
                s.sensors.mem_used_gb,
                s.sensors.mem_total_gb,
                crate::features::memory_trim::tier_name(cur_tier)
            )
        } else {
            format!("当前档位：{}", crate::features::memory_trim::tier_name(cur_tier))
        };
        out.push(section_title("一键整理内存档位"));
        out.push(grouped_card_with_dividers(
            vec![
                choice_row(
                    "第 1 档 · 轻量清理",
                    Some("仅瘦身后台进程工作集，无需管理员权限。"),
                    cur_tier == 1,
                    c,
                    ctx.message(MainMsg::SetRamTrimTier(1)),
                ),
                choice_row(
                    "第 2 档 · 标准清理（默认）",
                    Some("工作集 + 系统文件/卷/注册表缓存 + 低优先级备用列表 + 内存页合并（推荐，流畅不卡顿）。"),
                    cur_tier == 2,
                    c,
                    ctx.message(MainMsg::SetRamTrimTier(2)),
                ),
                choice_row(
                    "第 3 档 · 深度清理",
                    Some("全区域深度清理：包含第 2 档全部 + 刷新修改页列表 + 清理全部备用内存列表（释放最彻底）。"),
                    cur_tier == 3,
                    c,
                    ctx.message(MainMsg::SetRamTrimTier(3)),
                ),
                action_row(
                    Some("\u{E950}"),
                    if self.ram_trimming { "正在整理内存…" } else { "立即按当前档位整理内存" },
                    Some(&mem_cur_desc),
                    Some(if self.ram_trimming { "进行中" } else { "立即整理" }),
                    c,
                    ctx.message(MainMsg::RunRamTrim(cur_tier)),
                ),
            ],
            c,
        ));

        // Language
        let lang = s.app.language.as_str();
        out.push(section_title(&t("Language")));
        out.push(grouped_card_with_dividers(
            vec![
                choice_row(
                    &t("Same as Windows"),
                    Some(&t("Russian or Simplified Chinese when Windows uses it, otherwise English.")),
                    lang == "Auto",
                    c,
                    ctx.message(MainMsg::LangSelect("Auto")),
                ),
                choice_row(
                    "English",
                    None,
                    lang == "English",
                    c,
                    ctx.message(MainMsg::LangSelect("English")),
                ),
                choice_row(
                    "Русский",
                    None,
                    lang == "Russian",
                    c,
                    ctx.message(MainMsg::LangSelect("Russian")),
                ),
                choice_row(
                    "简体中文",
                    None,
                    lang == "Chinese",
                    c,
                    ctx.message(MainMsg::LangSelect("Chinese")),
                ),
            ],
            c,
        ));

        // Tray menu customization section
        out.push(section_title(&t("Tray menu")));
        out.push(grouped_card_with_dividers(
            vec![
                toggle_row(
                    None,
                    "中键单击托盘图标整理内存",
                    Some("鼠标中键松开时按已保存的档位整理内存。"),
                    crate::reactor::tray_middle_trim_enabled(),
                    true,
                    c,
                    ctx.callback(MainMsg::ToggleTrayMiddleTrim),
                ),
                action_row(
                    Some("\u{E713}"),
                    &t("Customize"),
                    Some(&t("Choose which items appear in the tray context menu.")),
                    None,
                    c,
                    ctx.message(MainMsg::OpenTrayCustomize(true)),
                ),
            ],
            c,
        ));

        // MagicDeck's own appearance is independent of the Windows schedule.
        let cur_theme_idx = match s.app.theme.as_str() {
            "light" => Some(1),
            "dark" => Some(2),
            _ => Some(0),
        };
        out.push(section_title("MagicDeck"));
        out.push(grouped_card(vec![combo_row_enabled(
            &t("Theme"),
            vec![t("Same as Windows"), t("Light"), t("Dark")],
            cur_theme_idx,
            DYNAMIC_COMBO_MIN_WIDTH,
            true,
            format!(
                "app-theme-{}-{}",
                crate::i18n::resolved_lang(),
                self.theme_revision
            ),
            ctx.callback(MainMsg::ThemeSelect),
        )]));

        // Window backdrop section
        let cur_backdrop = s.app.backdrop.as_str();
        out.push(section_title(&t("Window backdrop")));
        out.push(grouped_card_with_dividers(
            vec![
                choice_row(
                    "Acrylic",
                    Some(&t("Translucent blur behind the window.")),
                    cur_backdrop == "acrylic",
                    c,
                    ctx.message(MainMsg::BackdropSelect("acrylic")),
                ),
                choice_row(
                    "Mica",
                    Some(&t("Windows 11 material tinted by your wallpaper.")),
                    cur_backdrop == "mica",
                    c,
                    ctx.message(MainMsg::BackdropSelect("mica")),
                ),
                choice_row(
                    &t("Solid background"),
                    Some(&t("Opaque background with no blur.")),
                    cur_backdrop == "none",
                    c,
                    ctx.message(MainMsg::BackdropSelect("none")),
                ),
            ],
            c,
        ));

        // PC Manager compatibility section
        let compat = &s.pc_manager_compat;
        let oem = compat.oem;
        let takeover_subtitle = if self.oem_osd_busy {
            "正在操作官方服务…"
        } else {
            oem.summary()
        };
        let takeover_badge = if self.oem_osd_busy {
            "处理中"
        } else if !oem.observed {
            "状态未知"
        } else if compat.mode != "full" {
            "未接管"
        } else if oem.conflicts() {
            "待接管"
        } else if oem.update_active() {
            "OSD 已接管"
        } else {
            "已接管"
        };
        out.push(section_title(&t("PC Manager compatibility")));
        out.push(grouped_card_with_dividers(
            vec![
                choice_row(
                    &t("Full control"),
                    Some("MagicDeck 直接接管所有 Fn 快捷键与 OSD 弹窗，并停用冲突的官方 OSD、管家与自动更新服务。"),
                    compat.mode == "full",
                    c,
                    ctx.message(MainMsg::PcManagerCompatMode("full")),
                ),
                choice_row(
                    &t("Auto (coexist with PC Manager)"),
                    Some(&t("Yields Fn/OSD handling when HONOR or HUAWEI PC Manager is running, keeping Honor Connect / Huawei Share working.")),
                    compat.mode == "auto",
                    c,
                    ctx.message(MainMsg::PcManagerCompatMode("auto")),
                ),
                choice_row(
                    &t("Always yield Fn/OSD"),
                    Some(&t("Lets PC Manager handle all Fn hotkeys and OSD popups.")),
                    compat.mode == "yield",
                    c,
                    ctx.message(MainMsg::PcManagerCompatMode("yield")),
                ),
                action_row(
                    Some("\u{E72E}"),
                    "立即接管并停用官方 OSD 与自动更新服务",
                    Some(takeover_subtitle),
                    Some(takeover_badge),
                    c,
                    ctx.message(MainMsg::TakeoverOemOsd),
                ),
                action_row(
                    Some("\u{E72C}"),
                    "恢复官方 OSD 与电脑管家服务",
                    Some("重新将官方 OSDServer 等服务设为自动启动，并切回兼容模式"),
                    None,
                    c,
                    ctx.message(MainMsg::RestoreOemOsd),
                ),
            ],
            c,
        ));

        // Service actions
        out.push(section_title(&t("Service tools")));
        out.push(grouped_card_with_dividers(
            vec![
                action_row(
                    Some("\u{E7E8}"),
                    &t("Disable all background activity"),
                    Some("一键关闭应用自动配置、键盘定时、电池自动省电和自动主题切换。"),
                    None,
                    c,
                    ctx.message(MainMsg::DisableAllBackground),
                ),
                action_row(
                    Some("\u{E7F4}"),
                    &t("Reset graphics driver"),
                    Some(&t("Sends Win+Ctrl+Shift+B to recover HDMI/USB-C audio or display glitches without rebooting.")),
                    None,
                    c,
                    ctx.message(MainMsg::ResetGpuDriver),
                ),
                action_row(
                    Some("\u{E777}"),
                    &t("Reboot to UEFI firmware"),
                    Some(&t("Restarts the laptop directly into BIOS / UEFI setup.")),
                    None,
                    c,
                    ctx.message(MainMsg::RebootToUefi),
                ),
            ],
            c,
        ));

        // App
        let mut app_rows = vec![
            toggle_row(
                Some("\u{E7E8}"),
                &t("Start with Windows"),
                Some(&t("Opens in the tray when you sign in, with admin rights and no UAC prompt.")),
                s.app.autostart,
                true,
                c,
                ctx.callback(MainMsg::ToggleStartup),
            ),
            action_row(
                Some("\u{E74E}"),
                &t("Back up settings"),
                Some(&t("Saves every choice to a small file, for a Windows reinstall.")),
                None,
                c,
                ctx.message(MainMsg::BackupSettings),
            ),
            action_row(
                Some("\u{E777}"),
                &t("Restore settings"),
                Some(&t("Reads such a file and applies its choices to the laptop.")),
                None,
                c,
                ctx.message(MainMsg::RestoreSettings),
            ),
            action_row(
                Some("\u{E9D9}"),
                &t("Copy diagnostics"),
                Some(&t("Versions, laptop, what works, settings and the end of the log, for a bug report. No serial number; nothing is sent.")),
                None,
                c,
                ctx.message(MainMsg::CopyDiagnostics),
            ),
            toggle_row(
                Some("\u{E895}"),
                &t("Tell me about new versions"),
                Some(&t("Once a week, asks GitHub whether a newer version is out. Sends only the app's version and downloads nothing.")),
                s.app.update_check,
                true,
                c,
                ctx.callback(MainMsg::ToggleUpdateCheck),
            ),
        ];
        if self.update_url.is_some() {
            if let Some(upd) = &self.update_status {
                let upd_btn = if self.update_installing {
                    t("Updating…")
                } else {
                    t("Install update")
                };
                app_rows.push(action_row(
                    Some("\u{E896}"),
                    upd,
                    Some("校验版本签名并下载新版 MagicDeck.exe 启动更新。"),
                    Some(&upd_btn),
                    c,
                    ctx.message(MainMsg::InstallUpdateNow),
                ));
                app_rows.push(action_row(
                    Some("\u{E8A7}"),
                    &t("Open release page"),
                    Some(&t("Opens the release page on GitHub: download the new exe there and run it to update.")),
                    Some(&t("Update")),
                    c,
                    ctx.message(MainMsg::OpenUpdateRelease),
                ));
            }
        } else {
            app_rows.push(action_row(
                Some("\u{E896}"),
                &t("Check again"),
                None,
                self.update_status.as_deref(),
                c,
                ctx.message(MainMsg::CheckUpdates),
            ));
        }
        app_rows.push(info_row(
            Some("\u{E946}"),
            &t("Version"),
            None,
            Some(&s.app.version_display),
            c,
        ));
        out.push(section_title(&t("App")));
        out.push(grouped_card_with_dividers(app_rows, c));

        // About
        out.push(section_title(&t("About")));
        out.push(grouped_card_with_dividers(
            vec![
                info_row(
                    Some("\u{E946}"),
                    &t("Unofficial software"),
                    Some(&t("Unofficial tool for HONOR & HUAWEI laptops. Not made, endorsed or supported by HONOR or HUAWEI. HONOR, HUAWEI, MagicBook and MateBook are trademarks of their owners.")),
                    None,
                    c,
                ),
                info_row(
                    Some("\u{E734}"),
                    &t("Credits"),
                    Some(&t("Built in pure Rust to replace HONOR & HUAWEI PC Manager's bloatware. Inspired by art14-helper (hrach-gevorgyan) and G-Helper (seerge).")),
                    None,
                    c,
                ),
                info_row(
                    Some("\u{E8A5}"),
                    &t("License"),
                    Some(&t("Free software under the GNU General Public License v3: use, study, change and share it; versions you share stay free too. Comes with no warranty.")),
                    None,
                    c,
                ),
            ],
            c,
        ));

        // Uninstall card
        out.push(grouped_card(vec![action_row(
            Some("\u{E74D}"),
            &t("Uninstall"),
            Some(&t("Removes the app with its autostart and settings. You confirm first.")),
            None,
            c,
            ctx.message(MainMsg::OpenUninstall),
        )]));

        out
    }

    fn render_tray_customize(&self, ctx: &mut ViewContext<Self>, c: UiColors) -> Vec<View> {
        use crate::ui::tray_menu::{item_placement, TrayPlacement};
        let s = &self.snap;

        let mut items: Vec<(&'static str, String, &'static str)> = vec![
            ("performance", t("Power mode"), "\u{EC4A}"),
            ("charge", t("Charge limit"), "\u{E83F}"),
        ];
        if s.gpu_mux.supported {
            items.push(("gpu", t("Graphics"), "\u{F211}"));
        }
        items.extend([
            ("refresh_rate", "屏幕刷新率".into(), "\u{E7F4}"),
            ("black_curtain", "黑屏幕布".into(), "\u{E708}"),
            ("keep_awake", t("Keep awake"), "\u{EC32}"),
            ("popup_blocker", "弹窗拦截".into(), "\u{F140}"),
            ("startup", t("Start with Windows"), "\u{E7E8}"),
        ]);

        let rows: Vec<View> = items
            .into_iter()
            .map(|(id, label, icon)| {
                let cur = item_placement(id);
                let title = TextBlock::new()
                    .text(label)
                    .font_size(14.0)
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(1);
                let btns = StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(6.0)
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(2)
                    .children((
                        hand_btn_wide(
                            "主菜单",
                            cur == TrayPlacement::Main,
                            true,
                            0.0,
                            ctx.message(MainMsg::SetTrayPlacement {
                                id,
                                placement: TrayPlacement::Main,
                            }),
                        ),
                        hand_btn_wide(
                            "更多",
                            cur == TrayPlacement::More,
                            true,
                            0.0,
                            ctx.message(MainMsg::SetTrayPlacement {
                                id,
                                placement: TrayPlacement::More,
                            }),
                        ),
                        hand_btn_wide(
                            "隐藏",
                            cur == TrayPlacement::Hidden,
                            true,
                            0.0,
                            ctx.message(MainMsg::SetTrayPlacement {
                                id,
                                placement: TrayPlacement::Hidden,
                            }),
                        ),
                    ));

                Border::new()
                    .padding(Thickness::xy(16.0, 10.0))
                    .content(
                        Grid::new()
                            .columns([
                                GridLength::Auto,
                                GridLength::Star(1.0),
                                GridLength::Auto,
                            ])
                            .column_spacing(12.0)
                            .children((
                                FontIcon::new()
                                    .glyph(icon)
                                    .font_size(16.0)
                                    .foreground(c.secondary)
                                    .vertical_alignment(VerticalAlignment::Center)
                                    .grid_column(0),
                                title,
                                btns,
                            )),
                    )
                    .into()
            })
            .collect();

        let style_is_classic = s.app.tray_menu_style == "standard";
        let style_row = Border::new()
            .padding(Thickness::xy(16.0, 10.0))
            .content(
                Grid::new()
                    .columns([GridLength::Star(1.0), GridLength::Auto])
                    .column_spacing(12.0)
                    .children((
                        StackPanel::new()
                            .spacing(2.0)
                            .vertical_alignment(VerticalAlignment::Center)
                            .children((
                                TextBlock::new().text("托盘菜单风格").font_size(14.0),
                                TextBlock::new()
                                    .text("经典（Win32 深色自适应）常驻约 10 MB 且右键秒开；现代（WinUI 3）含 XAML 渲染会增加常驻内存。切换后可点击右侧立即生效。")
                                    .font_size(12.0)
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
                                    "经典（推荐）",
                                    style_is_classic,
                                    true,
                                    0.0,
                                    ctx.message(MainMsg::TrayMenuStyle("standard")),
                                ),
                                hand_btn_wide(
                                    "现代",
                                    !style_is_classic,
                                    true,
                                    0.0,
                                    ctx.message(MainMsg::TrayMenuStyle("large")),
                                ),
                                Button::new()
                                    .style(ButtonStyle::Subtle)
                                    .content("立即重启托盘")
                                    .is_enabled(!self.tray_restart_in_flight)
                                    .on_click(ctx.message(MainMsg::RestartTrayDaemon)),
                            )),
                    )),
            )
            .into();

        vec![
            grouped_card_with_dividers(rows, c),
            grouped_card_with_dividers(
                vec![
                    button_row(
                        "应用精简布局",
                        Some("主菜单保留 6 项常用操作，刷新率、防休眠和弹窗拦截收进“更多”，不删除未知旧项"),
                        "应用精简布局",
                        false,
                        c,
                        ctx.message(MainMsg::ApplyCompactTrayLayout),
                    ),
                    style_row,
                ],
                c,
            ),
            grouped_card(vec![info_row(
                Some("\u{E946}"),
                "打开主界面、一键整理内存与退出始终显示在托盘右键菜单中。",
                None,
                None,
                c,
            )]),
        ]
    }
}

// ---- Navigation & page helpers ----

fn refresh_on_page_entry(page: &str) -> bool {
    matches!(page, "home" | "performance" | "gpu" | "cooling" | "battery_display" | "input" | "system")
}

fn is_sensor_page(page: &str) -> bool {
    matches!(page, "home" | "performance" | "gpu" | "cooling")
}

fn normalize_page(page: &str) -> String {
    match page {
        "home" | "" => "home",
        "performance" | "power_mode" => "performance",
        "gpu" => "gpu",
        "cooling" => "cooling",
        "battery_display" | "charge" | "display" | "awake" | "keep_awake" => "battery_display",
        "auto_theme" | "solar" | "solarswitch" => "auto_theme",
        "input" | "keyboard" | "fn" | "hotkeys" | "touchpad" | "audio" | "sound" => "input",
        "cleaner" | "cleanup" => "cleaner",
        "security" => "security",
        "popup_blocker" | "popup" => "popup_blocker",
        "game_mode" | "gamemode" => "game_mode",
        "drivers" => "drivers",
        "system" => "system",
        _ => "home",
    }
    .to_string()
}

fn nav_parent(page: &str) -> &str {
    page
}

/// The framework may echo programmatic parent selection changes. Preserve the
/// actual detail route unless a different navigation destination was selected.
fn selection_target(actual_page: &str, selected_tag: &str) -> Option<String> {
    let target = normalize_page(selected_tag);
    (nav_parent(actual_page) != target).then_some(target)
}

fn popup_summary_may_change(msg: &super::popup_blocker_page::PopupBlockerMsg) -> bool {
    use super::popup_blocker_page::PopupBlockerMsg::*;
    matches!(msg,
        Refresh | ToggleMaster(_) | TogglePauseOneHour | ToggleHideUntriggered(_) |
        ToggleGroupEnabled { .. } | ToggleRuleEnabled { .. } | DeleteRule(_) |
        SaveDraft | ImportPicked(Some(_)) | BlockRecord(_) | BlockSelectedRecords |
        ToggleRecordEnabled(_) | SetRetentionDays(_) | AddProtectedExe | RemoveProtectedExe(_)
    )
}

fn build_nav_items(snap: &AppSnapshot) -> Vec<(&'static str, String, &'static str)> {
    let mut items = vec![
        ("home", "主页概览".into(), "\u{E80F}"),
        ("performance", "性能与电源".into(), "\u{EC4A}"),
    ];
    if snap.gpu_mux.supported || snap.gpu_oc.nvapi_supported {
        items.push(("gpu", "显卡与超频".into(), "\u{F211}"));
    }
    if snap.cooling.supported || snap.cooling.fan_clean_supported {
        items.push(("cooling", "散热与风扇".into(), "\u{E945}"));
    }
    items.push(("game_mode", "游戏模式".into(), "\u{E7FC}"));
    items.extend([
        ("battery_display", "电池与显示".into(), "\u{E83F}"),
        ("auto_theme", match crate::i18n::resolved_lang() { "zh" => "自动切换主题", "ru" => "Автотема", _ => "Auto Theme" }.into(), "\u{E706}"),
        ("input", "输入与外设".into(), "\u{E765}"),
        ("cleaner", "磁盘清理".into(), "\u{E74D}"),
        ("security", t("Security Center"), "\u{EA18}"),
        ("popup_blocker", t("Popup blocker"), "\u{F140}"),
        ("drivers", "驱动与日程".into(), "\u{E895}"),
    ]);
    items
}

fn page_description(page: &str) -> Option<String> {
    let text = match page {
        "performance" => "硬件性能模式 (Fn+P)、狂战 5 档、Windows 电源策略、CPU 睿频与功耗解锁。",
        "gpu" => "显卡工作模式切换、NVIDIA 核心/显存超频、功耗温度上限与驱动帧率限制。",
        "cooling" => "传感器监控、双风扇强冷/除尘、自定义温控曲线及散热噪音排查。",
        "game_mode" => "白名单与无边框/全屏自动识别，提供狂战模式切换、无注入 ETW 帧率与顶部状态条、黑白名单管理。",
        "battery_display" => "电池养护与自定义充电区间、刷新率色彩、黑屏幕布与防休眠。",
        "auto_theme" => match crate::i18n::resolved_lang() {
            "zh" => "按固定时间或日出日落切换 Windows 深浅模式。",
            "ru" => "Меняйте тему Windows по времени или по восходу и закату.",
            _ => "Switch Windows themes at fixed times or at sunrise and sunset.",
        },
        "input" => "Fn 锁定、F10–F12 自定义按键、键盘背光、触控板与音频控制。",
        "cleaner" => "按需勾选扫描系统与软件垃圾、WinSxS 诊断修复与冗余驱动清理。",
        "security" => return Some("接管 Windows 安全中心与 Defender 防护、历史隔离与弹窗规则。".into()),
        "popup_blocker" => return Some(t("Manage application rules, window records and screenshot-based rule capture.")),
        "drivers" => "BIOS 与官方驱动检测更新及本机驱动一键备份。",
        "system" => "开机自启、电脑管家接管策略、外观主题、托盘定制与诊断。",
        _ => return None,
    };
    Some(text.to_string())
}

pub(super) fn short_name(text: &str) -> String {
    match text.find(|c| matches!(c, '(' | ':' | '·' | '（' | '：')) {
        Some(idx) if idx > 0 => text[..idx].trim().to_string(),
        _ => text.trim().to_string(),
    }
}

pub(super) fn is_dgpu_inactive(state: &str) -> bool {
    state.eq_ignore_ascii_case("sleeping")
        || state.eq_ignore_ascii_case("notpresent")
        || state.eq_ignore_ascii_case("not_present")
}

#[cfg(test)]
mod tests {
    #[test]
    fn gpu_worker_spawn_failure_preserves_draft_and_allows_retry() {
        use super::{submit_gpu_oc, Draft, GpuOffsets};
        let mut draft = Draft::default();
        let applied = GpuOffsets { core: 10, memory: 20 };
        let edited = GpuOffsets { core: 30, memory: 50 };
        draft.observe_applied(applied);
        draft.edit(edited);
        let before = draft.clone();
        let mut in_flight = false;

        assert!(!submit_gpu_oc(&mut draft, &mut in_flight, edited, || false));
        assert_eq!(draft, before);
        assert!(!in_flight);
        assert!(!draft.awaiting_readback());

        assert!(submit_gpu_oc(&mut draft, &mut in_flight, edited, || true));
        assert!(in_flight && draft.awaiting_readback());
        assert!(draft.observe_applied(edited));
        assert!(!draft.is_dirty());
    }

    #[test]
    fn snapshot_spawn_failure_releases_initial_and_followup_reservations() {
        use super::{start_queued_snapshot, RefreshQueue};
        let mut queue = RefreshQueue::default();
        assert!(queue.request(false));
        assert!(!start_queued_snapshot(&mut queue, || false));

        assert!(queue.request(true));
        assert!(start_queued_snapshot(&mut queue, || true));
        assert!(!queue.request(true));
        assert!(queue.finish());
        assert!(!start_queued_snapshot(&mut queue, || false));

        assert!(queue.request(true));
        assert!(start_queued_snapshot(&mut queue, || true));
        assert!(!queue.finish());
    }

    #[test]
    fn security_routes_preserve_legacy_navigation_and_parent() {
        use super::{nav_parent, normalize_page, selection_target};
        assert_eq!(normalize_page("security"), "security");
        assert_eq!(normalize_page("popup"), "popup_blocker");
        assert_eq!(normalize_page("popup_blocker"), "popup_blocker");
        assert_eq!(nav_parent("popup_blocker"), "popup_blocker");
        assert_eq!(nav_parent("security"), "security");
        assert_eq!(nav_parent("cleaner"), "cleaner");
        assert_eq!(normalize_page("invented"), "home");
        assert_eq!(normalize_page("cleanup"), "cleaner");
        assert_eq!(normalize_page("gamemode"), "game_mode");
        assert_eq!(selection_target("popup_blocker", "popup_blocker"), None);
        assert_eq!(selection_target("popup_blocker", "security"), Some("security".into()));
        assert_eq!(selection_target("security", "security"), None);
        assert_eq!(selection_target("popup_blocker", "home"), Some("home".into()));
        assert_eq!(selection_target("popup_blocker", "cleanup"), Some("cleaner".into()));
    }

    #[test]
    fn popup_summary_invalidates_on_persistence_not_draft_edits() {
        use super::popup_summary_may_change;
        use crate::ui::popup_blocker_page::{DraftField, PopupBlockerMsg::*};
        for msg in [Refresh, ToggleMaster(true), TogglePauseOneHour, SaveDraft,
                    DeleteRule("r".into()), BlockSelectedRecords, ImportPicked(Some("rules.json".into())),
                    ToggleHideUntriggered(true), ToggleRecordEnabled(false), AddProtectedExe] {
            assert!(popup_summary_may_change(&msg));
        }
        for msg in [OpenNewRule, EditDraft(DraftField::DisplayName("draft".into())),
                    CancelDraft, SearchRecords("example".into()), ToggleGroupExpanded("app".into()),
                    ImportPicked(None), ClearAllRecords] {
            assert!(!popup_summary_may_change(&msg));
        }
    }

    #[test]
    fn maps_charge_target_percent_with_once_override() {
        use crate::features::charge_limit::effective_target_percent;
        assert_eq!(effective_target_percent(false, Some("Home"), None, None), 70);
        assert_eq!(effective_target_percent(false, Some("Office"), None, None), 90);
        assert_eq!(effective_target_percent(false, Some("Travel"), None, None), 100);
        assert_eq!(effective_target_percent(false, Some("Custom:70-85"), None, None), 85);
        assert_eq!(effective_target_percent(false, None, None, None), 100);
        assert_eq!(effective_target_percent(true, Some("Home"), None, None), 100);
        assert_eq!(effective_target_percent(true, Some("Custom:70-85"), None, None), 100);
    }

    #[test]
    fn estimates_charge_eta_respecting_limit_and_edge_cases() {
        use crate::features::charge_limit::estimate_charge_minutes;
        // 75 Wh battery at 50% charging to Home 70% (15 Wh remaining) at 30 W => 30 min
        assert_eq!(estimate_charge_minutes(50, 70, 75_000, 30.0), Some(30));
        // Already at or above limit => None
        assert_eq!(estimate_charge_minutes(70, 70, 75_000, 30.0), None);
        assert_eq!(estimate_charge_minutes(85, 70, 75_000, 30.0), None);
        // Trickle charge below 1.5 W or zero capacity => None
        assert_eq!(estimate_charge_minutes(50, 100, 75_000, 0.8), None);
        assert_eq!(estimate_charge_minutes(50, 100, 0, 45.0), None);
    }

    #[test]
    fn maps_hotkey_and_kb_auto_combo_indices() {
        use super::{
            hotkey_combo_index, hotkey_key_slot, kb_auto_mode_from_flags, KbAutoMode, HOTKEY_IDS,
            KB_AUTO_MODE_OPTIONS,
        };
        assert_eq!(hotkey_combo_index("Nothing"), 0);
        assert_eq!(hotkey_combo_index("Snipping"), 9);
        assert_eq!(hotkey_combo_index("Custom"), HOTKEY_IDS.len());
        assert_eq!(hotkey_combo_index("custom"), HOTKEY_IDS.len());
        assert_eq!(hotkey_combo_index("Unknown"), 0);
        assert_eq!(hotkey_key_slot("F10"), Some(0));
        assert_eq!(hotkey_key_slot("F11"), Some(1));
        assert_eq!(hotkey_key_slot("F12"), Some(2));
        assert_eq!(hotkey_key_slot("F9"), None);

        assert_eq!(kb_auto_mode_from_flags(false, false), KbAutoMode::Off);
        assert_eq!(kb_auto_mode_from_flags(true, false), KbAutoMode::FollowTheme);
        assert_eq!(kb_auto_mode_from_flags(false, true), KbAutoMode::Schedule);
        assert_eq!(kb_auto_mode_from_flags(true, true), KbAutoMode::FollowTheme);
        assert_eq!(KB_AUTO_MODE_OPTIONS, [KbAutoMode::Off, KbAutoMode::FollowTheme, KbAutoMode::Schedule]);
    }
}
