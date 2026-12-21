use crate::features::{
    charge_limit, devices, display, drivers, hotkeys, keep_awake, schedule, touchpad,
};
use crate::hardware::privileged;
use crate::i18n::{t, tf};
use crate::maintenance::backup;
use crate::native::{registry, win32};
use crate::reactor::{build_diagnostics, RefreshQueue};
use crate::state::{collect_snapshot, read_appearance, AppSnapshot};
use crate::ui::osd_window;
use chrono::Datelike;
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::time::Duration;
use windows_reactor::*;

static MAIN_LIVE: AtomicBool = AtomicBool::new(false);
static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);

pub fn is_open() -> bool {
    MAIN_LIVE.load(Ordering::SeqCst)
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
    TickSensors,
    ExternalRefresh,
    SnapshotReady(AppSnapshot),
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
    BatterySaverThreshold(u32),
    ToggleAutoSaver(bool),
    ToggleAutoSaverTurbo(bool),
    AutoSaverDimDelta(u32),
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
    ToggleKbSchedule(bool),
    KbScheduleStart(Option<usize>),
    KbScheduleEnd(Option<usize>),
    KbScheduleLevel(&'static str),
    ToggleKbTheme(bool),
    KbThemeLight(Option<usize>),
    KbThemeDark(Option<usize>),
    ToggleKbOffOnLock(bool),
    ToggleKbOffOnLowBattery(bool),
    // Fn & Hotkeys
    FnMode(&'static str),
    HotkeySelect { key: &'static str, action: &'static str },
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
    GpuPowerLimits { tgp: u32, temp: u32, cpu: u32 },
    NvFpsLimit(u32),
    NvPowerMode(&'static str),
    RebootNow,
    // Custom charge / Hunter gear / Manual RAM Trim
    CustomChargeStart(u8),
    CustomChargeEnd(u8),
    ApplyCustomCharge,
    CustomChargeDone(Result<String, String>),
    HunterGear(u8),
    SetRamTrimTier(u8),
    RunRamTrim(u8),
    RamTrimDone(Result<crate::features::memory_trim::MemoryTrimReport, String>),
    // Cleaner & GameMode pages
    Cleaner(super::cleaner_page::CleanerMsg),
    GameMode(super::game_mode_page::GameModeMsg),
    // Drivers
    LoadDrivers,
    DriversDone(Result<drivers::DriverCatalogResult, String>),
    DownloadDriver { url: String, title: String },
    DriverDownloadDone(Result<String, String>),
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
    ThemeSelect(&'static str),
    BackdropSelect(&'static str),
    TrayMenuStyle(&'static str),
    ToggleTrayMiddleTrim(bool),
    OpenTrayCustomize(bool),
    ToggleTrayItem { id: &'static str, visible: bool },
    SetTrayPlacement { id: &'static str, placement: crate::ui::tray_menu::TrayPlacement },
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

pub struct MainWindow {
    snap: AppSnapshot,
    page: String,
    last_seq: u64,
    last_nav_seq: u64,
    sensor_timer: Option<ComponentTimer>,
    backup_timer: Option<ComponentTimer>,
    snapshots: RefreshQueue,
    gpu_oc_in_flight: bool,
    gpu_oc_draft: Option<(i32, i32)>,
    error: Option<String>,
    info: Option<String>,
    toast_seq: u64,
    toast_timer: Option<ComponentTimer>,
    driver_profile: drivers::DriverProfile,
    driver_catalog: Option<drivers::DriverCatalogResult>,
    drivers_loading: bool,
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
    ram_trimming: bool,
    oem_osd_busy: bool,
    cleaner_state: super::cleaner_page::CleanerState,
    game_mode_state: super::game_mode_page::GameModeState,
    nav_pane_open: bool,
}

impl Drop for MainWindow {
    fn drop(&mut self) {
        MAIN_LIVE.store(false, Ordering::SeqCst);
        MAIN_HWND.store(0, Ordering::SeqCst);
        MAIN_SENDER.with(|s| *s.borrow_mut() = None);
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
        MAIN_LIVE.store(true, Ordering::SeqCst);
        MAIN_SENDER.with(|s| *s.borrow_mut() = Some(ctx.sender()));
        let _ = ctx.run_window(move |raw| {
            let h = raw.as_raw() as isize;
            MAIN_HWND.store(h, Ordering::SeqCst);
            win32::focus_hwnd(h);
            MainMsg::Navigate(None)
        });
        let sensor_timer = Some(ctx.set_timeout(Duration::from_secs(3), MainMsg::TickSensors));
        let backup_timer = if drivers::is_backup_running() {
            Some(ctx.set_timeout(Duration::from_millis(200), MainMsg::TickBackup))
        } else {
            None
        };
        let initial_page = normalize_page(input.start_page.as_deref().unwrap_or("home"));
        let (update_status, update_url) =
            match crate::maintenance::updater::cached_available_update() {
                Some((tag, url)) => (Some(tf("Version {0} is out", &[&tag])), Some(url)),
                None => (None, None),
            };
        let snap = collect_snapshot(false);
        let custom_charge_start = snap.charge.custom_start;
        let custom_charge_end = snap.charge.custom_end;
        let mut snapshots = RefreshQueue::default();
        if snapshots.request(false) {
            Self::start_snapshot(ctx, false);
        }
        let nav_pane_open =
            registry::read_hkcu_flag(registry::H_SUPER_KEY, "Ui.NavPaneOpen").unwrap_or(true);
        let mut this = Self {
            snap,
            page: initial_page,
            last_seq: input.refresh_seq,
            last_nav_seq: input.nav_seq,
            sensor_timer,
            backup_timer,
            snapshots,
            gpu_oc_in_flight: false,
            gpu_oc_draft: None,
            error: None,
            info: None,
            toast_seq: 0,
            toast_timer: None,
            driver_profile: drivers::read_profile(),
            driver_catalog: None,
            drivers_loading: false,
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
            ram_trimming: false,
            oem_osd_busy: false,
            cleaner_state: Default::default(),
            game_mode_state: Default::default(),
            nav_pane_open,
        };
        if this.page == "drivers" {
            this.start_drivers(ctx);
        } else if this.page == "game_mode" {
            this.game_mode_state.ensure_loaded(ctx);
        }
        this
    }

    fn update(&mut self, msg: MainMsg, ctx: &ComponentContext<Self>) {
        let prev_info = self.info.clone();
        if ctx.input().nav_seq != self.last_nav_seq {
            self.last_nav_seq = ctx.input().nav_seq;
            if let Some(p) = &ctx.input().start_page {
                let norm = normalize_page(p);
                if norm != self.page {
                    self.page = norm;
                    self.error = None;
                    self.info = None;
                    if !is_sensor_page(&self.page) {
                        crate::hardware::gpu_load::release_gpu_pdh();
                    }
                    if self.page == "drivers"
                        && self.driver_catalog.is_none()
                        && !self.drivers_loading
                    {
                        self.start_drivers(ctx);
                    } else if self.page == "game_mode" {
                        self.game_mode_state.ensure_loaded(ctx);
                    }
                }
            }
        }
        if ctx.input().refresh_seq != self.last_seq {
            self.last_seq = ctx.input().refresh_seq;
            self.request_snapshot(ctx, false);
        }

        match msg {
            MainMsg::ExternalRefresh => {
                self.request_snapshot(ctx, false);
                if self.page == "game_mode" {
                    self.game_mode_state.start_refresh(ctx);
                }
            }
            MainMsg::SnapshotReady(mut s) => {
                if self.snapshots.finish() {
                    // A change arrived during the read. Don't revert the user's selection.
                    Self::start_snapshot(ctx, false);
                } else {
                    if self.gpu_oc_in_flight {
                        s.gpu_oc.core_offset_mhz = self.snap.gpu_oc.core_offset_mhz;
                        s.gpu_oc.mem_offset_mhz = self.snap.gpu_oc.mem_offset_mhz;
                    }
                    self.snap = s;
                }
            }
            MainMsg::Navigate(Some(tag)) => {
                self.page = normalize_page(&tag);
                self.error = None;
                self.info = None;
                if !is_sensor_page(&self.page) {
                    crate::hardware::gpu_load::release_gpu_pdh();
                }
                if self.page == "drivers" && self.driver_catalog.is_none() && !self.drivers_loading
                {
                    self.start_drivers(ctx);
                } else if self.page == "game_mode" {
                    self.game_mode_state.ensure_loaded(ctx);
                }
            }
            MainMsg::Navigate(None) => {}
            MainMsg::TickSensors => {
                let is_fg = win32::is_app_foreground();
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
                // Optimistically update UI immediately; BIOS Off preset sleeps 1s in background
                self.snap.charge.current = Some(preset.to_string());
                self.snap.charge.chosen = Some(preset.to_string());
                self.snap.charge.once = false;
                let done = ctx.completion();
                std::thread::spawn(move || {
                    let res = privileged::run_action("charge-limit", preset, true);
                    if res.is_ok() {
                        charge_limit::save_chosen(preset);
                    }
                    let _ = done.complete(MainMsg::ChargePresetDone { preset, res });
                });
            }
            MainMsg::ChargePresetDone { preset: _, res } => {
                if let Err(e) = res {
                    self.error = Some(t(&e));
                } else {
                    self.error = None;
                }
                self.refresh(ctx);
            }
            MainMsg::ToggleChargeOnce(on) => {
                // Optimistically flip the switch immediately so it never freezes for 2-3s
                self.snap.charge.once = on;
                let pl = win32::get_power_state().plugged_in;
                let done = ctx.completion();
                std::thread::spawn(move || {
                    let res = charge_limit::set_charge_once(on, pl);
                    let _ = done.complete(MainMsg::ChargeOnceDone(res));
                });
            }
            MainMsg::ChargeOnceDone(res) => {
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
            MainMsg::ToggleKbSchedule(on) => {
                schedule::set_enabled(on);
                let done = ctx.completion();
                std::thread::spawn(move || {
                    let _ = schedule::tick();
                    let _ = done.complete(MainMsg::PrivDone(Ok(())));
                });
            }
            MainMsg::KbScheduleStart(Some(h)) => {
                schedule::set_start_hour(h as u32);
                let done = ctx.completion();
                std::thread::spawn(move || {
                    let _ = schedule::tick();
                    let _ = done.complete(MainMsg::PrivDone(Ok(())));
                });
            }
            MainMsg::KbScheduleStart(None) => {}
            MainMsg::KbScheduleEnd(Some(h)) => {
                schedule::set_end_hour(h as u32);
                let done = ctx.completion();
                std::thread::spawn(move || {
                    let _ = schedule::tick();
                    let _ = done.complete(MainMsg::PrivDone(Ok(())));
                });
            }
            MainMsg::KbScheduleEnd(None) => {}
            MainMsg::KbScheduleLevel(lvl) => {
                schedule::set_level(lvl);
                let done = ctx.completion();
                std::thread::spawn(move || {
                    let _ = schedule::tick();
                    let _ = done.complete(MainMsg::PrivDone(Ok(())));
                });
            }
            MainMsg::ToggleKbTheme(on) => {
                let res = crate::features::keyboard_light::set_theme_enabled(on);
                if let Err(e) = res {
                    self.error = Some(e);
                    self.refresh(ctx);
                } else {
                    let done = ctx.completion();
                    std::thread::spawn(move || {
                        let _ = crate::features::keyboard_light::reconcile_theme(true);
                        let _ = done.complete(MainMsg::PrivDone(Ok(())));
                    });
                }
            }
            MainMsg::KbThemeLight(Some(idx)) => {
                let lvl = crate::features::keyboard_light::THEME_LEVELS
                    .get(idx)
                    .copied()
                    .unwrap_or("Off");
                if let Err(e) = crate::features::keyboard_light::set_theme_light_level(lvl) {
                    self.error = Some(e);
                    self.refresh(ctx);
                } else {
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
                if let Err(e) = crate::features::keyboard_light::set_theme_dark_level(lvl) {
                    self.error = Some(e);
                    self.refresh(ctx);
                } else {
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
            MainMsg::HotkeySelect { key, action } => {
                if let Err(e) = hotkeys::set_hotkey(key, action, None) {
                    self.error = Some(e);
                } else {
                    self.refresh(ctx);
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
                    } else {
                        self.refresh(ctx);
                    }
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
                self.snap.performance.honor_mode = val.to_string();
                self.snap.performance.ac_preferred_mode = val.to_string();
                self.error = None;
                let done = ctx.completion();
                std::thread::spawn(move || {
                    let res = privileged::run_action("performance-mode", val, true);
                    let _ = done.complete(MainMsg::PerfModeDone { mode: val, res });
                });
            }
            MainMsg::PerfModeDone { mode, res } => {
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
                    }
                }
                self.refresh(ctx);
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
                if let Err(e) = win32::set_power_overlay_mode(val) {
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
                std::thread::spawn(move || {
                    let res = if win32::is_elevated() {
                        crate::features::gpu_mux::apply_mode(mode)
                    } else {
                        privileged::run_action("gpu-mode", mode, true)
                            .map(|_| mode == "Discrete")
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
                if c_mhz == self.snap.gpu_oc.core_offset_mhz
                    && m_mhz == self.snap.gpu_oc.mem_offset_mhz
                {
                    self.gpu_oc_draft = None;
                } else {
                    self.gpu_oc_draft = Some((c_mhz, m_mhz));
                }
                self.error = None;
            }
            MainMsg::GpuOcApply => {
                if self.gpu_oc_in_flight {
                    return;
                }
                let (c_mhz, m_mhz) = self.gpu_oc_draft.unwrap_or((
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
                self.error = None;
                self.info = None;
                self.gpu_oc_in_flight = true;
                let arg = format!("{c_mhz},{m_mhz}");
                let done = ctx.completion();
                std::thread::spawn(move || {
                    let result = privileged::run_action("gpu-oc", &arg, true);
                    let _ = done.complete(MainMsg::GpuOcWorkerDone {
                        applied: (c_mhz, m_mhz),
                        result,
                    });
                });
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
                self.error = None;
                self.info = None;
                self.gpu_oc_in_flight = true;
                let arg = format!("{c_mhz},{m_mhz}");
                let done = ctx.completion();
                std::thread::spawn(move || {
                    let result = privileged::run_action("gpu-oc", &arg, true);
                    let _ = done.complete(MainMsg::GpuOcWorkerDone {
                        applied: (c_mhz, m_mhz),
                        result,
                    });
                });
            }
            MainMsg::GpuOcWorkerDone { applied, result } => {
                self.gpu_oc_in_flight = false;
                match result {
                    Ok(()) => {
                        self.snap.gpu_oc.core_offset_mhz = applied.0;
                        self.snap.gpu_oc.mem_offset_mhz = applied.1;
                        self.gpu_oc_draft = None;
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
                    }
                }
            }
            MainMsg::ToggleGpuOcBoot(on) => {
                crate::features::gpu_oc::set_apply_on_boot(on);
                self.snap.gpu_oc.apply_on_boot = on;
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
            MainMsg::ApplyCustomCharge => {
                let start = self.custom_charge_start;
                let end = self.custom_charge_end;
                let arg = format!("Custom:{start}-{end}");
                self.snap.charge.current = Some(arg.clone());
                self.snap.charge.chosen = Some(arg.clone());
                self.snap.charge.custom_start = start;
                self.snap.charge.custom_end = end;
                self.snap.charge.once = false;
                let done = ctx.completion();
                std::thread::spawn(move || {
                    let res = if win32::is_elevated() {
                        charge_limit::apply_custom_range(start, end)
                    } else {
                        privileged::run_action("charge-limit", &arg, true)
                    }
                    .map(|_| {
                        charge_limit::save_chosen(&arg);
                        format!("已应用自定义充电区间 {start}%–{end}%")
                    });
                    let _ = done.complete(MainMsg::CustomChargeDone(res));
                });
            }
            MainMsg::CustomChargeDone(res) => {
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
                let arg = g.to_string();
                self.run_priv_async("hunter-gear", &arg, ctx);
                osd_window::post_popup_dots(
                    osd_window::PopupIcon::PowerHunter,
                    format!("狂战 {g} 档"),
                    Some(crate::features::performance_mode::hunter_gear_label(g).to_string()),
                    (g, 5),
                    None,
                );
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
                        self.info = Some(format!(
                            "{} · {}",
                            memory_trim::trim_result_title(&rep),
                            memory_trim::format_trim_osd_subtitle(&rep),
                        ));
                        memory_trim::post_trim_osd(&rep);
                    }
                    Err(e) => {
                        osd_window::post_popup_sized(
                            osd_window::PopupIcon::Warning,
                            "内存清理失败",
                            Some(e.clone()),
                            None,
                            Some(300.0),
                        );
                        self.error = Some(e);
                    }
                }
                self.refresh(ctx);
            }
            MainMsg::Cleaner(msg) => {
                let notify_bg = self.page != "cleaner"
                    && matches!(
                        &msg,
                        super::cleaner_page::CleanerMsg::ScanDone(_)
                            | super::cleaner_page::CleanerMsg::OpDone(_)
                    );
                let (err, info) = self.cleaner_state.update(msg, ctx);
                if err.is_some() || info.is_some() {
                    self.error = err;
                    self.info = info;
                } else if notify_bg {
                    self.info = Some(self.cleaner_state.completion_banner());
                }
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
                let done = ctx.completion();
                std::thread::spawn(move || {
                    let res = drivers::download_package(&url, &title);
                    let _ = done.complete(MainMsg::DriverDownloadDone(res));
                });
            }
            MainMsg::DriverDownloadDone(res) => match res {
                Ok(path) => self.info = Some(path),
                Err(e) => self.error = Some(e),
            },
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
            MainMsg::ThemeSelect(val) => {
                let _ = crate::state::write_appearance(val, &self.snap.app.backdrop);
                self.refresh(ctx);
            }
            MainMsg::BackdropSelect(val) => {
                let _ = crate::state::write_appearance(&self.snap.app.theme, val);
                self.refresh(ctx);
            }
            MainMsg::TrayMenuStyle(val) => {
                let _ = crate::state::write_tray_menu_style(val);
                self.refresh(ctx);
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
            MainMsg::DisableAllBackground => {
                let _ = crate::features::app_profiles::set_enabled(false);
                schedule::set_enabled(false);
                let _ = crate::features::keyboard_light::set_theme_enabled(false);
                let _ = crate::features::keyboard_light::set_off_on_lock(false);
                let _ = crate::features::keyboard_light::set_off_on_low_battery(false);
                let _ = crate::features::power_tuning::set_auto_saver(false, false, 0);
                let _ = display::set_auto_rate(false);
                self.error = None;
                self.info = Some(t("All background triggers disabled. Hardware settings stay manual."));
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
                            self.info = Some(format!("{} ({n})", t("Restore settings")));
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
                self.run_priv("reboot-uefi", "true", ctx);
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
            MainMsg::BatterySaverThreshold(pct) => {
                if let Err(e) = crate::features::power_tuning::set_battery_saver_threshold(pct) {
                    self.error = Some(e);
                } else {
                    self.error = None;
                    self.refresh(ctx);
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
                                    Err(format!("提权恢复失败 (退出码 {c})"))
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
        if self.info != prev_info {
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
                .initial_placement(crate::ui::osd_window::centered_placement(1040.0, 740.0))
                .constraints(WindowConstraints {
                    min_width: Some(720.0),
                    min_height: Some(500.0),
                    ..Default::default()
                }),
        );

        let nav_items = build_nav_items(&self.snap);
        let page_title = if self.page == "system" {
            t("Settings")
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
                    .is_selected(self.page == id),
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
        if self.page == "system" && self.tray_customize_open {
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
                    .severity(InfoBarSeverity::Informational)
                    .message(info.clone())
                    .on_closed(ctx.message(MainMsg::DismissInfo)),
            ));
        }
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

        let mut host_children: Vec<KeyedView> = vec![keyed("page-scroll", scroll)];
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
                ctx.callback(|tag: Option<Rc<str>>| MainMsg::Navigate(tag.map(|s| s.to_string()))),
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
        root
    }
}

impl MainWindow {
    fn run_priv(&mut self, action: &'static str, arg: &str, ctx: &ComponentContext<Self>) -> bool {
        match privileged::run_action(action, arg, true) {
            Ok(()) => {
                self.error = None;
                self.refresh(ctx);
                true
            }
            Err(e) => {
                self.error = Some(t(&e));
                false
            }
        }
    }

    fn run_priv_async(&mut self, action: &'static str, arg: &str, ctx: &ComponentContext<Self>) {
        self.error = None;
        let arg_owned = arg.to_string();
        let done = ctx.completion();
        std::thread::spawn(move || {
            let res = privileged::run_action(action, &arg_owned, true);
            let _ = done.complete(MainMsg::PrivDone(res));
        });
    }

    fn run_priv_quiet(&mut self, action: &'static str, arg: &str, ctx: &ComponentContext<Self>) {
        self.error = None;
        let arg_owned = arg.to_string();
        let done = ctx.completion();
        std::thread::spawn(move || {
            let res = privileged::run_action(action, &arg_owned, true);
            let _ = done.complete(MainMsg::PrivDoneQuiet(res));
        });
    }

    fn start_snapshot(ctx: &ComponentContext<Self>, with_sensors: bool) {
        let done = ctx.completion();
        std::thread::spawn(move || {
            let _ = done.complete(MainMsg::SnapshotReady(collect_snapshot(with_sensors)));
        });
    }

    fn request_snapshot(&mut self, ctx: &ComponentContext<Self>, periodic: bool) {
        if self.snapshots.request(!periodic) {
            Self::start_snapshot(ctx, periodic);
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
            "game_mode" | "gamemode" => self.game_mode_state.render(&self.snap, ctx, c),
            "drivers" => self.render_drivers(ctx, c),
            "system" => self.render_system(ctx, c),
            _ => self.render_home(ctx, c),
        }
    }

    fn render_home(&self, ctx: &mut ViewContext<Self>, c: UiColors) -> Vec<View> {
        let s = &self.snap;
        let pct = s.power.percent.unwrap_or(0);
        let pct_txt = s
            .power
            .percent
            .map(|v| format!("{v}%"))
            .unwrap_or_else(|| "—".into());

        // Compact battery line: status + live watts / charger watts (wear goes on limit_line)
        let mut battery_line = if s.power.charging {
            t("Charging")
        } else if s.power.plugged_in {
            t("Plugged in")
        } else if let Some(secs) = s.power.seconds_left {
            let total_mins = secs / 60;
            let hrs = total_mins / 60;
            let mins = total_mins % 60;
            if hrs >= 1 {
                let hs = hrs.to_string();
                let ms = mins.to_string();
                tf("On battery · {0} h {1} min left", &[&hs, &ms])
            } else {
                let ms = mins.to_string();
                tf("On battery · {0} min left", &[&ms])
            }
        } else {
            t("On battery")
        };
        if let Some(w) = s.battery_watts {
            if w.abs() >= 0.05 {
                let ws = format!("{:.1}", w.abs());
                battery_line.push_str(" · ");
                battery_line.push_str(&tf("{0:0.0} W", &[&ws]));
            }
        }
        if s.power.plugged_in {
            if s.power.charging {
                if let (Some(cur_pct), Some(bh), Some(w)) = (
                    s.power.percent,
                    &s.battery_health,
                    s.battery_watts,
                ) {
                    let target_pct = crate::features::charge_limit::effective_target_percent(
                        s.charge.once,
                        s.charge.current.as_deref().or(s.charge.chosen.as_deref()),
                        Some(s.charge.custom_end),
                        s.sensors.charge_end,
                    );
                    if let Some(total_mins) =
                        crate::features::charge_limit::estimate_charge_minutes(
                            cur_pct,
                            target_pct,
                            bh.full_mwh,
                            w,
                        )
                    {
                        let target_s = target_pct.to_string();
                        if total_mins >= 60 {
                            let hs = (total_mins / 60).to_string();
                            let ms = (total_mins % 60).to_string();
                            battery_line.push_str(" · ");
                            battery_line.push_str(&tf("{0} h {1} min to {2}%", &[&hs, &ms, &target_s]));
                        } else if total_mins > 0 {
                            let ms = total_mins.to_string();
                            battery_line.push_str(" · ");
                            battery_line.push_str(&tf("{0} min to {1}%", &[&ms, &target_s]));
                        }
                    }
                }
            }
            if let Some(cw) = s.sensors.charger_watts {
                let cws = cw.to_string();
                battery_line.push_str(" · ");
                battery_line.push_str(&tf("Charger {0} W", &[&cws]));
            }
        } else if s.power.seconds_left.is_none() {
            if let (Some(cur_pct), Some(bh), Some(w)) = (
                s.power.percent.map(|v| v as f64),
                &s.battery_health,
                s.battery_watts,
            ) {
                let rate_mw = w.abs() * 1000.0;
                if rate_mw >= 1500.0 && bh.full_mwh > 0 {
                    let rem_mwh = (bh.full_mwh as f64) * (cur_pct / 100.0);
                    let mins = ((rem_mwh / rate_mw) * 60.0).round() as u32;
                    if mins >= 60 {
                        let hs = (mins / 60).to_string();
                        let ms = (mins % 60).to_string();
                        battery_line.push_str(" · ");
                        battery_line.push_str(&tf("~{0} h {1} min", &[&hs, &ms]));
                    } else if mins > 0 {
                        let ms = mins.to_string();
                        battery_line.push_str(" · ");
                        battery_line.push_str(&tf("~{0} min", &[&ms]));
                    }
                }
            }
        }

        let mut limit_line = if s.charge.once {
            t("Charging to 100% once, then the limit")
        } else {
            match s.charge.current.as_deref().or(s.charge.chosen.as_deref()) {
                Some("Off") => t("No charge limit"),
                Some("Home") => tf("Charge limit {0}", &["40–70%"]),
                Some("Office") => tf("Charge limit {0}", &["70–90%"]),
                Some("Travel") => tf("Charge limit {0}", &["95–100%"]),
                Some(raw) => {
                    if let Some((cs, ce)) = crate::features::charge_limit::parse_custom_preset(raw) {
                        tf("Charge limit {0}", &[&format!("{cs}–{ce}%")])
                    } else {
                        t("Charge limit not read yet")
                    }
                }
                _ => t("Charge limit not read yet"),
            }
        };
        if let Some(bh) = &s.battery_health {
            let wear = 100u32.saturating_sub(bh.health_percent);
            let ws = wear.to_string();
            limit_line.push_str(" · ");
            limit_line.push_str(&tf("wear {0}%", &[&ws]));
        }

        let battery_ring = Grid::new().width(76.0).height(76.0).children((
            ProgressRing::new()
                .is_indeterminate(false)
                .minimum(0.0)
                .maximum(100.0)
                .value(pct as f64)
                .width(76.0)
                .height(76.0),
            TextBlock::new()
                .text(pct_txt)
                .font_size(17.0)
                .font_weight(FontWeight::SEMI_BOLD)
                .horizontal_alignment(HorizontalAlignment::Center)
                .vertical_alignment(VerticalAlignment::Center),
        ));

        let device_card = Border::new()
            .background(Brush::Theme(ThemeBrush::CardBackground))
            .border_brush(Brush::Theme(ThemeBrush::CardStroke))
            .border_thickness(Thickness::uniform(1.0))
            .corner_radius(8.0)
            .padding(Thickness::new(24.0, 22.0, 24.0, 22.0))
            .content(
                Grid::new()
                    .columns([GridLength::Auto, GridLength::Star(1.0), GridLength::Auto])
                    .column_spacing(20.0)
                    .children((
                        FontIcon::new()
                            .glyph("\u{E7F8}")
                            .font_size(44.0)
                            .foreground(c.accent)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(0),
                        StackPanel::new()
                            .spacing(4.0)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(1)
                            .children((
                                TextBlock::new()
                                    .text(s.specs.laptop_name.clone())
                                    .font_size(20.0)
                                    .font_weight(FontWeight::SEMI_BOLD),
                                TextBlock::new()
                                    .text(s.specs.laptop_details.clone())
                                    .font_size(13.0)
                                    .foreground(c.tertiary),
                            )),
                        StackPanel::new()
                            .orientation(Orientation::Horizontal)
                            .spacing(22.0)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(2)
                            .children((
                                StackPanel::new()
                                    .spacing(4.0)
                                    .vertical_alignment(VerticalAlignment::Center)
                                    .children((
                                        TextBlock::new()
                                            .text(battery_line)
                                            .font_size(14.0)
                                            .horizontal_alignment(HorizontalAlignment::Right),
                                        TextBlock::new()
                                            .text(limit_line)
                                            .font_size(13.0)
                                            .foreground(c.tertiary)
                                            .horizontal_alignment(HorizontalAlignment::Right),
                                    )),
                                battery_ring,
                            )),
                    )),
            )
            .into();

        // Quick settings tiles
        let awake_val = if s.keep_awake.remote_mode {
            t("Remote mode")
        } else if !s.keep_awake.active {
            t("Off")
        } else if let Some(iso) = &s.keep_awake.until_iso {
            if iso == "until turned off" {
                t("On")
            } else if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(iso) {
                let local = dt.with_timezone(&chrono::Local).format("%H:%M").to_string();
                tf("Until {0:t}", &[&local])
            } else {
                t("On")
            }
        } else {
            t("On")
        };
        let kb_val = t(s.keyboard.current.as_deref().unwrap_or("Off"));
        let rate_val = if s.display.auto_rate {
            t("Auto")
        } else if let Some(hz) = s.display.info.as_ref().and_then(|i| i.current_hz) {
            let hzs = hz.to_string();
            tf("{0} Hz", &[&hzs])
        } else {
            "—".to_string()
        };
        let color_val = match s.display.color_mode.as_str() {
            "sRGB" => "sRGB".to_string(),
            "DisplayP3" => "P3".to_string(),
            "AdobeRGB" => "Adobe RGB".to_string(),
            _ => t("Native"),
        };
        let perf_val = match s.performance.honor_mode.as_str() {
            "Performance" => "高能模式".to_string(),
            "Hunter" => {
                if s.performance.hunter_supported {
                    format!("狂战 {} 档", s.performance.hunter_gear.clamp(1, 5))
                } else {
                    "狂战模式".to_string()
                }
            }
            _ => "智能模式".to_string(),
        };
        let fn_is_media = s.hotkeys.fn_mode.as_deref() == Some("Media");
        let fn_val = if fn_is_media {
            t("Media keys")
        } else {
            short_name(&t("Standard F-keys (F5 = reload)"))
        };
        let (hk_tile_title, hk_tile_val) = if s.hotkeys.f11_f12_supported {
            let f12_lbl = HOTKEY_IDS
                .iter()
                .find(|(id, _)| *id == s.hotkeys.f12_action)
                .map(|(_, l)| t(l))
                .unwrap_or_else(|| t("Nothing"));
            (t("F10 – F12 keys"), format!("F12: {f12_lbl}"))
        } else {
            let f10_lbl = HOTKEY_IDS
                .iter()
                .find(|(id, _)| *id == s.hotkeys.f10_action)
                .map(|(_, l)| t(l))
                .unwrap_or_else(|| t("Nothing"));
            (t("F10 key"), format!("F10: {f10_lbl}"))
        };

        let charge_val = if s.charge.once {
            t("100% once")
        } else {
            match s.charge.current.as_deref().or(s.charge.chosen.as_deref()) {
                Some("Home") => t("Home§charge"),
                Some("Office") => t("Office"),
                Some("Travel") => t("Travel"),
                Some("Off") => t("Off"),
                Some(v) => charge_limit::parse_custom_preset(v)
                    .map(|(cs, ce)| format!("自定义 {cs}–{ce}%"))
                    .unwrap_or_else(|| "—".to_string()),
                None => "—".to_string(),
            }
        };

        let mut quick_items: Vec<View> = Vec::new();
        let mut tiles_data: Vec<(&str, String, String, bool, Callback<()>)> = vec![
            (
                "\u{EC4A}",
                t("Power mode"),
                perf_val,
                false,
                ctx.message(MainMsg::Navigate(Some("performance".into()))),
            ),
            (
                "\u{E83F}",
                t("Charge limit"),
                charge_val,
                false,
                ctx.message(MainMsg::Navigate(Some("battery_display".into()))),
            ),
        ];
        if s.cooling.supported {
            let cool_val = if s.cooling.fan_full {
                t("Turbo fan")
            } else if s.cooling.custom_curve_enabled {
                t("Custom curve")
            } else {
                t("Auto")
            };
            tiles_data.push((
                "\u{E945}",
                t("Cooling"),
                cool_val,
                false,
                ctx.message(MainMsg::Navigate(Some("cooling".into()))),
            ));
        }
        if s.gpu_mux.supported || s.gpu_oc.nvapi_supported {
            let g_val = match s.gpu_mux.effective_mode.as_str() {
                "Smart" => "智能切换".to_string(),
                "Integrated" => "集显模式".to_string(),
                "Discrete" => "独显直连".to_string(),
                _ => "双显卡混合".to_string(),
            };
            tiles_data.push((
                "\u{F211}",
                "显卡与超频".into(),
                g_val,
                false,
                ctx.message(MainMsg::Navigate(Some("gpu".into()))),
            ));
        }
        if s.keyboard.supported {
            tiles_data.push((
                "\u{E765}",
                t("Keyboard light"),
                kb_val,
                false,
                ctx.message(MainMsg::Navigate(Some("input".into()))),
            ));
        }
        tiles_data.push((
            "\u{E7F4}",
            t("Refresh rate"),
            rate_val,
            false,
            ctx.message(MainMsg::Navigate(Some("battery_display".into()))),
        ));
        if s.display.color_supported {
            tiles_data.push((
                "\u{E790}",
                t("Color mode"),
                color_val,
                false,
                ctx.message(MainMsg::Navigate(Some("battery_display".into()))),
            ));
        }
        tiles_data.extend([
            (
                "\u{EC32}",
                t("Keep awake"),
                awake_val,
                false,
                ctx.message(MainMsg::Navigate(Some("battery_display".into()))),
            ),
            (
                "\u{E72E}",
                t("Top row keys"),
                fn_val,
                true,
                ctx.message(MainMsg::FnMode(if fn_is_media { "Standard" } else { "Media" })),
            ),
            (
                "\u{E8A7}",
                hk_tile_title,
                hk_tile_val,
                false,
                ctx.message(MainMsg::Navigate(Some("input".into()))),
            ),
        ]);

        if s.sound.spatial_supported {
            let is_spatial = s.sound.spatial_audio.unwrap_or(false);
            tiles_data.push((
                "\u{E767}",
                t("Sound"),
                if is_spatial { t("Spatial") } else { t("Stereo") },
                true,
                ctx.message(MainMsg::SetSpatialAudio(!is_spatial)),
            ));
        }

        if s.touchscreen_supported {
            let is_on = !s.touchscreen_off;
            tiles_data.push((
                "\u{E7C9}",
                t("Touchscreen"),
                if is_on { t("On") } else { t("Off") },
                true,
                ctx.message(MainMsg::ToggleTouchscreen(!is_on)),
            ));
        }

        let tier_lbl = crate::features::memory_trim::tier_name(s.app.ram_trim_tier);
        let mem_sub = if s.sensors.mem_total_gb > 0.1 {
            let pct = s.sensors.mem_load_pct.unwrap_or(0);
            format!(
                "{pct}% · {:.1}/{:.0} GiB · {tier_lbl}",
                s.sensors.mem_used_gb, s.sensors.mem_total_gb
            )
        } else {
            format!("手动点击整理 · {tier_lbl}")
        };
        tiles_data.push((
            "\u{E950}",
            if self.ram_trimming { "正在整理内存…".into() } else { "一键整理内存".into() },
            mem_sub,
            false,
            ctx.message(MainMsg::RunRamTrim(s.app.ram_trim_tier)),
        ));
        tiles_data.push((
            "\u{E74D}",
            "磁盘清理".into(),
            "DISM++ 空间回收".into(),
            false,
            ctx.message(MainMsg::Navigate(Some("cleaner".into()))),
        ));

        let trailing_odd = if tiles_data.len() % 2 == 1 {
            tiles_data.pop()
        } else {
            None
        };
        let num_rows = (tiles_data.len() + 1) / 2;
        let row_defs = vec![GridLength::Auto; num_rows];
        for (idx, (glyph, title, val, switches, cb)) in tiles_data.into_iter().enumerate() {
            let col = (idx % 2) as i32;
            let row = (idx / 2) as i32;
            quick_items.push(quick_tile(glyph, &title, &val, switches, col, row, c, cb));
        }
        let pairs_grid = Grid::new()
            .columns([GridLength::Star(1.0), GridLength::Star(1.0)])
            .column_spacing(10.0)
            .row_spacing(10.0)
            .rows(row_defs)
            .children(quick_items);
        let quick_grid: View = if let Some((glyph, title, val, switches, cb)) = trailing_odd {
            let centered_row = Grid::new()
                .columns([GridLength::Star(1.0), GridLength::Star(2.0), GridLength::Star(1.0)])
                .children((quick_tile(glyph, &title, &val, switches, 1, 0, c, cb),));
            StackPanel::new()
                .spacing(10.0)
                .children((pairs_grid, centered_row))
                .into()
        } else {
            pairs_grid.into()
        };

        // Hardware 2x2 summary
        let cpu_parts: Vec<String> = [
            s.sensors.cpu_temp_c.map(|v| format!("{v}°C")),
            s.sensors.cpu_load_pct.map(|v| format!("{v}%")),
        ]
        .into_iter()
        .flatten()
        .collect();
        let cpu_t = if cpu_parts.is_empty() {
            "—".into()
        } else {
            cpu_parts.join(" · ")
        };
        let fans = match (s.sensors.fan1_rpm, s.sensors.fan2_rpm) {
            (Some(a), Some(b)) if a > 0 || b > 0 => {
                let a_s = a.to_string();
                let b_s = b.to_string();
                Some(tf("{0} / {1} rpm", &[&a_s, &b_s]))
            }
            (Some(0), _) => Some(t("Off")),
            (Some(a), _) => {
                let a_s = a.to_string();
                Some(tf("{0} rpm", &[&a_s]))
            }
            _ => None,
        };
        let gpu_temp = if is_dgpu_inactive(&s.sensors.dgpu_power_state) {
            Some(t("Sleeping"))
        } else {
            s.sensors.gpu_temp_c.map(|g| format!("{g}°C"))
        };
        let gpu_parts: Vec<String> = [gpu_temp, fans].into_iter().flatten().collect();
        let gpu_val = if gpu_parts.is_empty() {
            "—".into()
        } else {
            gpu_parts.join(" · ")
        };

        let bat_val = if let Some(bh) = &s.battery_health {
            let hp = bh.health_percent.to_string();
            if let Some(cycles) = bh.cycles {
                let cs = cycles.to_string();
                tf("{0}% · {1} cycles", &[&hp, &cs])
            } else {
                format!("{hp}%")
            }
        } else {
            s.power
                .percent
                .map(|p| format!("{p}%"))
                .unwrap_or_else(|| "—".into())
        };

        let mut mem_parts = Vec::new();
        if let Some(st) = &s.specs.storage_text {
            mem_parts.push(st.clone());
        }
        if let Some(ram) = s.specs.ram_gb {
            let rs = ram.to_string();
            mem_parts.push(tf("{0} GB RAM", &[&rs]));
        }
        if let Some(vram) = s.specs.vram_gb {
            let vs = vram.to_string();
            mem_parts.push(tf("{0} GB VRAM", &[&vs]));
        }
        let mem_val = if mem_parts.is_empty() {
            "—".into()
        } else {
            mem_parts.join(" · ")
        };

        let hw_card: View = Grid::new()
            .columns([GridLength::Star(1.0), GridLength::Star(1.0)])
            .rows([GridLength::Auto, GridLength::Auto])
            .column_spacing(10.0)
            .row_spacing(10.0)
            .children((
                hw_cell("\u{E9D9}", &s.specs.cpu_name, &cpu_t, 0, 0, c),
                hw_cell("\u{E7F4}", &s.specs.gpu_name, &gpu_val, 1, 0, c),
                hw_cell("\u{E83F}", &t("Battery"), &bat_val, 0, 1, c),
                hw_cell("\u{E95F}", &t("Storage & memory"), &mem_val, 1, 1, c),
            ))
            .into();

        // Contextual daily tip
        let tip_text = home_tip(s);
        let tip_card = grouped_card(vec![info_row(Some("\u{E82F}"), &tip_text, None, None, c)]);

        let mut out = Vec::new();
        if !s.app.elevated {
            out.push(grouped_card(vec![info_row(
                Some("\u{E7BA}"),
                &t("Administrator rights are needed to talk to the laptop BIOS."),
                Some(&t("Restart with admin rights")),
                None,
                c,
            )]));
        } else if !s.bios_wmi_available {
            out.push(grouped_card(vec![info_row(
                Some("\u{E7BA}"),
                &t("BIOS WMI driver (HnOsd / HwOsd) not found."),
                Some(&t("Install the manufacturer's OSD / Hotkey driver from Drivers to enable charge limit, Fn keys and sensors.")),
                None,
                c,
            )]));
        }
        out.extend([
            device_card,
            section_title(&t("Quick settings")),
            quick_grid.into(),
            section_title(&t("Hardware")),
            hw_card,
            tip_card,
        ]);
        out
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
        let cur = s.charge.current.as_deref().or(s.charge.chosen.as_deref());
        let presets = vec![
            choice_row(
                &t("Home · 40–70%"),
                Some(&t("Best for a laptop that lives on the charger: the battery stays in its gentlest range.")),
                cur == Some("Home"),
                c,
                ctx.message(MainMsg::ChargePreset("Home")),
            ),
            choice_row(
                &t("Office · 70–90%"),
                Some(&t("More charge for meetings away from the desk, still easier on the battery.")),
                cur == Some("Office"),
                c,
                ctx.message(MainMsg::ChargePreset("Office")),
            ),
            choice_row(
                &t("Travel · 95–100%"),
                Some(&t("Full battery for a day on the road.")),
                cur == Some("Travel"),
                c,
                ctx.message(MainMsg::ChargePreset("Travel")),
            ),
            choice_row(
                &t("Off · always 100%"),
                Some(&t("No limit: the battery charges fully every time.")),
                cur == Some("Off"),
                c,
                ctx.message(MainMsg::ChargePreset("Off")),
            ),
        ];

        let usable_once = s.charge.once
            || matches!(
                s.charge.chosen.as_deref(),
                Some("Home" | "Office" | "Travel")
            );
        let once_desc = if usable_once {
            t("A full battery this one time, for a trip. The limit comes back by itself when you unplug.")
        } else {
            t("Pick Home, Office or Travel first: this charges fully once, then goes back to that limit.")
        };

        let mut bat_rows = Vec::new();
        if let Some(bh) = &s.battery_health {
            let full_wh = format!("{:.1}", bh.full_mwh as f64 / 1000.0);
            let des_wh = format!("{:.1}", bh.designed_mwh as f64 / 1000.0);
            let mut detail = tf(
                "{0:0.0} Wh at full charge of {1:0.0} Wh designed",
                &[&full_wh, &des_wh],
            );
            if let Some(cycles) = bh.cycles {
                let cs = cycles.to_string();
                detail.push_str(&tf("; {0} charge cycles", &[&cs]));
            }
            let pct_str = format!("{}%", bh.health_percent);
            bat_rows.push(info_row(
                Some("\u{EB51}"),
                &t("Battery health"),
                Some(&detail),
                Some(&pct_str),
                c,
            ));
        }
        if self.battery_report_loading {
            bat_rows.push(info_row(
                Some("\u{E9F9}"),
                &t("Battery report"),
                Some(&t("This takes a few seconds.")),
                None,
                c,
            ));
        } else {
            bat_rows.push(action_row(
                Some("\u{E9F9}"),
                &t("Battery report"),
                Some(&t("Windows' detailed history: capacity over time, recent use and battery life, in the browser.")),
                None,
                c,
                ctx.message(MainMsg::OpenBatteryReport),
            ));
        }

        let mut charge_extras = vec![toggle_row(
            None,
            &t("Charge to 100% once"),
            Some(&once_desc),
            s.charge.once,
            usable_once,
            c,
            ctx.callback(MainMsg::ToggleChargeOnce),
        )];
        if s.charge.turbo_supported {
            charge_extras.push(toggle_row(
                None,
                &t("Charge Turbo"),
                Some(&t("Faster charging when supported by BIOS; generates extra heat.")),
                s.charge.turbo_enabled,
                true,
                c,
                ctx.callback(MainMsg::ToggleChargeTurbo),
            ));
        }

        let pt = &s.power_tuning;
        let sleep_rows = vec![
            choice_row(
                &t("Off"),
                None,
                pt.sleep_hibernate_dc_secs == 0,
                c,
                ctx.message(MainMsg::SleepHibernateDc(0)),
            ),
            choice_row(
                &t("After 30 minutes"),
                None,
                pt.sleep_hibernate_dc_secs == 1800,
                c,
                ctx.message(MainMsg::SleepHibernateDc(1800)),
            ),
            choice_row(
                &t("After 1 hour"),
                None,
                pt.sleep_hibernate_dc_secs == 3600,
                c,
                ctx.message(MainMsg::SleepHibernateDc(3600)),
            ),
            choice_row(
                &t("After 2 hours"),
                None,
                pt.sleep_hibernate_dc_secs >= 7200,
                c,
                ctx.message(MainMsg::SleepHibernateDc(7200)),
            ),
        ];

        let saver_thresh_rows = vec![
            choice_row(
                &t("Off"),
                None,
                pt.battery_saver_threshold == 0,
                c,
                ctx.message(MainMsg::BatterySaverThreshold(0)),
            ),
            choice_row(
                "20%",
                None,
                pt.battery_saver_threshold == 20,
                c,
                ctx.message(MainMsg::BatterySaverThreshold(20)),
            ),
            choice_row(
                "30%",
                None,
                pt.battery_saver_threshold == 30,
                c,
                ctx.message(MainMsg::BatterySaverThreshold(30)),
            ),
            choice_row(
                &t("Always"),
                None,
                pt.battery_saver_threshold >= 100,
                c,
                ctx.message(MainMsg::BatterySaverThreshold(100)),
            ),
        ];

        let auto_saver_sub = t("Automatically reduces power draw on battery and restores settings on AC.");
        let auto_saver_rows = vec![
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
            choice_row(
                &t("No brightness reduction"),
                None,
                pt.auto_saver_dim_delta == 0,
                c,
                ctx.message(MainMsg::AutoSaverDimDelta(0)),
            ),
            choice_row(
                &t("Dim screen by 15%"),
                None,
                pt.auto_saver_dim_delta == 15,
                c,
                ctx.message(MainMsg::AutoSaverDimDelta(15)),
            ),
            choice_row(
                &t("Dim screen by 20%"),
                None,
                pt.auto_saver_dim_delta == 20,
                c,
                ctx.message(MainMsg::AutoSaverDimDelta(20)),
            ),
            choice_row(
                &t("Dim screen by 30%"),
                None,
                pt.auto_saver_dim_delta >= 30,
                c,
                ctx.message(MainMsg::AutoSaverDimDelta(30)),
            ),
        ];

        let start_p = self.custom_charge_start;
        let end_p = self.custom_charge_end;
        let custom_active = s
            .charge
            .current
            .as_deref()
            .is_some_and(|v| v.starts_with("Custom:"));
        let custom_card = grouped_card_with_dividers(
            vec![
                info_row(
                    Some("\u{E83F}"),
                    "自定义充电范围",
                    Some(if custom_active {
                        "当前已激活自定义阈值区间"
                    } else {
                        "设置开始充电与停止充电百分比（间隔至少 5%）"
                    }),
                    Some(&format!("{start_p}% – {end_p}%")),
                    c,
                ),
                stepper_row(
                    "开始充电阈值",
                    Some("电量低于该值时开始充电（30% – 95%）"),
                    &format!("{start_p}%"),
                    start_p > 30,
                    start_p.saturating_add(5) <= end_p && start_p < 95,
                    c,
                    ctx.message(MainMsg::CustomChargeStart(start_p.saturating_sub(5))),
                    ctx.message(MainMsg::CustomChargeStart(start_p.saturating_add(5))),
                ),
                stepper_row(
                    "停止充电阈值",
                    Some("电量达到该值时停止充电（40% – 100%）"),
                    &format!("{end_p}%"),
                    end_p > start_p.saturating_add(5) && end_p > 40,
                    end_p < 100,
                    c,
                    ctx.message(MainMsg::CustomChargeEnd(end_p.saturating_sub(5))),
                    ctx.message(MainMsg::CustomChargeEnd(end_p.saturating_add(5))),
                ),
                button_row(
                    "应用自定义充电区间",
                    Some("写入笔记本电池控制器并记忆当前阈值"),
                    "应用区间",
                    true,
                    c,
                    ctx.message(MainMsg::ApplyCustomCharge),
                ),
            ],
            c,
        );

        let mut out = vec![
            grouped_card_with_dividers(presets, c),
            custom_card,
            grouped_card_with_dividers(charge_extras, c),
            section_title(&t("Sleep protection (S0 → S4 on battery)")),
            grouped_card_with_dividers(sleep_rows, c),
            section_title(&t("Windows Battery Saver threshold")),
            grouped_card_with_dividers(saver_thresh_rows, c),
            section_title(&t("Battery Auto-Saver")),
            grouped_card_with_dividers(auto_saver_rows, c),
            section_title(&t("Battery")),
            grouped_card_with_dividers(bat_rows, c),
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

        let sched_sub = if kb.schedule_paused {
            "当前时段已被手动调节暂停，将在下一切换整点自动恢复".to_string()
        } else {
            t("Turns the keyboard light on and off at whole hours.")
        };
        let hours: Vec<String> = (0..24).map(|h| format!("{h:02}:00")).collect();
        let sched_rows = vec![
            toggle_row(
                None,
                &t("Enabled"),
                Some(&sched_sub),
                kb.schedule_enabled,
                true,
                c,
                ctx.callback(MainMsg::ToggleKbSchedule),
            ),
            combo_row(
                &t("Turn on at"),
                hours.clone(),
                Some((kb.schedule_start_hour % 24) as usize),
                ctx.callback(MainMsg::KbScheduleStart),
            ),
            combo_row(
                &t("Turn off at"),
                hours,
                Some((kb.schedule_end_hour % 24) as usize),
                ctx.callback(MainMsg::KbScheduleEnd),
            ),
            choice_row(
                &format!("{}: {}", t("Scheduled brightness"), t("Dim")),
                None,
                kb.schedule_level == "Dim",
                c,
                ctx.message(MainMsg::KbScheduleLevel("Dim")),
            ),
            choice_row(
                &format!("{}: {}", t("Scheduled brightness"), t("Bright")),
                None,
                kb.schedule_level == "Bright",
                c,
                ctx.message(MainMsg::KbScheduleLevel("Bright")),
            ),
        ];

        let level_labels: Vec<String> = vec![t("Off"), t("Dim"), t("Bright")];
        let theme_idx = |lvl: &str| -> usize {
            crate::features::keyboard_light::THEME_LEVELS
                .iter()
                .position(|&x| x == lvl)
                .unwrap_or(0)
        };
        let sys_mode_txt = if kb.system_dark_mode {
            "深色模式"
        } else {
            "浅色模式"
        };
        let theme_sub = if kb.theme_enabled && kb.theme_paused {
            format!("已开启（当前系统为{sys_mode_txt}）· 手动调节暂停中，下次切换深浅色时恢复")
        } else if kb.theme_enabled {
            format!("已开启 · 正在跟随系统（当前为{sys_mode_txt}）")
        } else {
            format!("根据 Windows 深色 / 浅色模式自动切换键盘背光（当前为{sys_mode_txt}，开启将关闭定时开关）")
        };
        let theme_rows = vec![
            toggle_row(
                None,
                "跟随系统深浅",
                Some(&theme_sub),
                kb.theme_enabled,
                kb.supported,
                c,
                ctx.callback(MainMsg::ToggleKbTheme),
            ),
            combo_row(
                "浅色系统背光",
                level_labels.clone(),
                Some(theme_idx(&kb.theme_light_level)),
                ctx.callback(MainMsg::KbThemeLight),
            ),
            combo_row(
                "深色系统背光",
                level_labels,
                Some(theme_idx(&kb.theme_dark_level)),
                ctx.callback(MainMsg::KbThemeDark),
            ),
        ];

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
        items.push(section_title("跟随系统深浅"));
        items.push(dimmed_card(theme_rows, kb.supported, c));
        items.push(section_title(&t("Turn off when idle")));
        items.push(dimmed_card(idle_rows, kb.supported, c));
        items.push(section_title(&t("Schedule")));
        items.push(dimmed_card(sched_rows, kb.supported, c));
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
        for (key, cur, cmd) in [
            ("F10", hk.f10_action.as_str(), hk.f10_command.as_deref()),
            ("F11", hk.f11_action.as_str(), hk.f11_command.as_deref()),
            ("F12", hk.f12_action.as_str(), hk.f12_command.as_deref()),
        ] {
            let key_supported = key == "F10" || hk.f11_f12_supported;
            out.push(section_title(key));
            let mut rows: Vec<View> = Vec::new();
            if !key_supported {
                rows.push(info_row(
                    Some("\u{E7BA}"),
                    &t("Hardware PrtScr / Ins key on this model."),
                    None,
                    None,
                    c,
                ));
            }
            for &(action, label) in HOTKEY_IDS {
                rows.push(choice_row(
                    &t(label),
                    None,
                    cur == action,
                    c,
                    ctx.message(MainMsg::HotkeySelect { key, action }),
                ));
            }
            let custom_label = if cur == "Custom" {
                if let Some(path) = cmd {
                    let fname = std::path::Path::new(path)
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| path.to_string());
                    tf("Program: {0}", &[&fname])
                } else {
                    t("Choose a program…")
                }
            } else {
                t("Choose a program…")
            };
            rows.push(choice_row(
                &custom_label,
                if cur == "Custom" { cmd } else { None },
                cur == "Custom",
                c,
                ctx.message(MainMsg::HotkeyChooseProgram(key)),
            ));
            out.push(dimmed_card(rows, key_supported, c));
        }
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
                    gear_btns.push(
                        Border::new()
                            .pointer_cursor(InputSystemCursorShape::Hand)
                            .content(
                                Button::new()
                                    .style(if g == tier {
                                        ButtonStyle::Accent
                                    } else {
                                        ButtonStyle::Default
                                    })
                                    .content(lbl)
                                    .on_click(ctx.message(MainMsg::HunterGear(tier))),
                            )
                            .into(),
                    );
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
                    Border::new().pointer_cursor(InputSystemCursorShape::Hand).content(
                        Button::new()
                            .style(if cs.curve_preset == "quiet" {
                                ButtonStyle::Accent
                            } else {
                                ButtonStyle::Default
                            })
                            .content(t("Quiet"))
                            .on_click(ctx.message(MainMsg::FanPreset("quiet"))),
                    ),
                    Border::new().pointer_cursor(InputSystemCursorShape::Hand).content(
                        Button::new()
                            .style(if cs.curve_preset == "default" {
                                ButtonStyle::Accent
                            } else {
                                ButtonStyle::Default
                            })
                            .content(t("Factory"))
                            .on_click(ctx.message(MainMsg::FanPreset("default"))),
                    ),
                    Border::new().pointer_cursor(InputSystemCursorShape::Hand).content(
                        Button::new()
                            .style(if cs.curve_preset == "cool" {
                                ButtonStyle::Accent
                            } else {
                                ButtonStyle::Default
                            })
                            .content(t("Cool"))
                            .on_click(ctx.message(MainMsg::FanPreset("cool"))),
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
        // NVIDIA overclock — dimmed when dGPU is off
        let oc_ok = g.is_dgpu_active();
        let oc_busy = self.gpu_oc_in_flight;
        out.push(section_title(&t("NVIDIA overclock")));
        let saved_core = oc.core_offset_mhz;
        let saved_mem = oc.mem_offset_mhz;
        let (core, mem) = self.gpu_oc_draft.unwrap_or((saved_core, saved_mem));
        let draft_dirty = self.gpu_oc_draft.is_some();
        let core_str = format!("+{core} MHz");
        let mem_str = format!("+{mem} MHz");
        let core_sub = if draft_dirty && core != saved_core {
            format!("范围 0 至 +200 MHz（步进 25 MHz） · 当前已应用 +{saved_core} MHz")
        } else {
            t("Range 0 to +200 MHz (step 25 MHz).")
        };
        let mem_sub = if draft_dirty && mem != saved_mem {
            format!("范围 0 至 +500 MHz（步进 50 MHz） · 当前已应用 +{saved_mem} MHz")
        } else {
            t("Range 0 to +500 MHz (step 50 MHz).")
        };
        let apply_sub = if oc_busy {
            "正在下发超频参数…".to_string()
        } else if draft_dirty {
            format!(
                "待应用：核心 +{core} MHz · 显存 +{mem} MHz（已保存 +{saved_core} / +{saved_mem}）"
            )
        } else {
            format!("当前已应用并保存：核心 +{saved_core} MHz · 显存 +{saved_mem} MHz")
        };
        let mut oc_rows = Vec::new();
        if !oc_ok {
            let reason = if !oc.nvapi_supported {
                t("Not supported on this GPU.")
            } else {
                t("Enable the discrete GPU to adjust overclocking.")
            };
            oc_rows.push(info_row(Some("\u{E946}"), &reason, None, None, c));
        }
        oc_rows.extend([
            stepper_row(
                &t("Core clock offset"),
                Some(&core_sub),
                &core_str,
                oc_ok && !oc_busy && core > crate::features::gpu_oc::CORE_MIN_MHZ,
                oc_ok && !oc_busy && core < crate::features::gpu_oc::CORE_MAX_MHZ,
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
                oc_ok && !oc_busy && mem > crate::features::gpu_oc::MEM_MIN_MHZ,
                oc_ok && !oc_busy && mem < crate::features::gpu_oc::MEM_MAX_MHZ,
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
                "应用超频",
                Some(&apply_sub),
                "应用超频",
                oc_ok && !oc_busy,
                c,
                ctx.message(MainMsg::GpuOcApply),
            ),
            button_row(
                "回滚到原厂预设",
                Some("+150 MHz 核心 · +300 MHz 显存（直接下发并保存）"),
                "回滚到原厂预设",
                oc_ok && !oc_busy && !(saved_core == 150 && saved_mem == 300 && !draft_dirty),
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
                oc_ok && !oc_busy && (saved_core != 0 || saved_mem != 0 || draft_dirty),
                c,
                ctx.message(MainMsg::GpuOcClocks { core: 0, mem: 0 }),
            ),
            toggle_row(
                None,
                &t("Apply overclock on startup"),
                None,
                oc.apply_on_boot,
                oc_ok,
                c,
                ctx.callback(MainMsg::ToggleGpuOcBoot),
            ),
        ]);
        out.push(dimmed_card(oc_rows, oc_ok, c));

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

            if let Some(cat) = &self.driver_catalog {
                if !cat.packages.is_empty() {
                    v.push(section_title(&t("Updates available")));
                    let rows: Vec<View> = cat
                        .packages
                        .iter()
                        .take(30)
                        .map(|pkg| {
                            let sub = format!("{} · {}", pkg.category, pkg.version);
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
                    Some("仅瘦身非保护进程工作集，无需管理员权限。"),
                    cur_tier == 1,
                    c,
                    ctx.message(MainMsg::SetRamTrimTier(1)),
                ),
                choice_row(
                    "第 2 档 · 标准清理（默认）",
                    Some("工作集瘦身 + 清理低优先级备用内存列表（推荐）。"),
                    cur_tier == 2,
                    c,
                    ctx.message(MainMsg::SetRamTrimTier(2)),
                ),
                choice_row(
                    "第 3 档 · 深度清理",
                    Some("包含第 2 档全部 + 清理全部备用内存列表（不刷新修改页）。"),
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

        // Theme section
        let cur_theme = s.app.theme.as_str();
        out.push(section_title(&t("Theme")));
        out.push(grouped_card_with_dividers(
            vec![
                choice_row(
                    &t("Same as Windows"),
                    None,
                    cur_theme == "system",
                    c,
                    ctx.message(MainMsg::ThemeSelect("system")),
                ),
                choice_row(
                    &t("Light"),
                    None,
                    cur_theme == "light",
                    c,
                    ctx.message(MainMsg::ThemeSelect("light")),
                ),
                choice_row(
                    &t("Dark"),
                    None,
                    cur_theme == "dark",
                    c,
                    ctx.message(MainMsg::ThemeSelect("dark")),
                ),
            ],
            c,
        ));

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
                    Some("一键关闭应用自动配置、键盘定时与电池自动省电功能。"),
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
                        Border::new().pointer_cursor(InputSystemCursorShape::Hand).content(
                            Button::new()
                                .style(if cur != TrayPlacement::Hidden {
                                    ButtonStyle::Accent
                                } else {
                                    ButtonStyle::Default
                                })
                                .content("显示")
                                .on_click(ctx.message(MainMsg::SetTrayPlacement {
                                    id,
                                    placement: TrayPlacement::Main,
                                })),
                        ),
                        Border::new().pointer_cursor(InputSystemCursorShape::Hand).content(
                            Button::new()
                                .style(if cur == TrayPlacement::Hidden {
                                    ButtonStyle::Accent
                                } else {
                                    ButtonStyle::Default
                                })
                                .content("隐藏")
                                .on_click(ctx.message(MainMsg::SetTrayPlacement {
                                    id,
                                    placement: TrayPlacement::Hidden,
                                })),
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

        vec![
            grouped_card_with_dividers(rows, c),
            grouped_card(vec![info_row(
                Some("\u{E946}"),
                "打开主界面、实时状态、一键整理内存与退出始终显示在托盘右键菜单中。",
                None,
                None,
                c,
            )]),
        ]
    }
}

// ---- Helpers & Fluent UI building blocks ----

#[derive(Clone, Copy)]
pub(super) struct UiColors {
    pub(super) accent: Brush,
    pub(super) secondary: Brush,
    pub(super) tertiary: Brush,
    pub(super) divider: Brush,
    #[allow(dead_code)]
    pub(super) control_stroke: Brush,
}

impl UiColors {
    pub(super) fn for_mode(dark: bool) -> Self {
        if dark {
            Self {
                accent: Brush::Solid(Color { a: 255, r: 0x4C, g: 0xC2, b: 0xFF }),
                secondary: Brush::Solid(Color { a: 255, r: 0xC5, g: 0xC5, b: 0xC5 }),
                tertiary: Brush::Solid(Color { a: 255, r: 0x9A, g: 0x9A, b: 0x9A }),
                divider: Brush::Solid(Color { a: 255, r: 0x3A, g: 0x3A, b: 0x3A }),
                control_stroke: Brush::Solid(Color { a: 255, r: 0x9F, g: 0x9F, b: 0x9F }),
            }
        } else {
            Self {
                accent: Brush::Solid(Color { a: 255, r: 0x00, g: 0x5F, b: 0xB8 }),
                secondary: Brush::Solid(Color { a: 255, r: 0x5D, g: 0x5D, b: 0x5D }),
                tertiary: Brush::Solid(Color { a: 255, r: 0x76, g: 0x76, b: 0x76 }),
                divider: Brush::Solid(Color { a: 255, r: 0xE0, g: 0xE0, b: 0xE0 }),
                control_stroke: Brush::Solid(Color { a: 255, r: 0x87, g: 0x87, b: 0x87 }),
            }
        }
    }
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
        "input" | "keyboard" | "fn" | "hotkeys" | "touchpad" | "audio" | "sound" => "input",
        "cleaner" | "cleanup" => "cleaner",
        "game_mode" | "gamemode" => "game_mode",
        "drivers" => "drivers",
        "system" => "system",
        _ => "home",
    }
    .to_string()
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
        ("input", "输入与外设".into(), "\u{E765}"),
        ("cleaner", "磁盘清理".into(), "\u{E74D}"),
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
        "input" => "Fn 锁定、F10–F12 自定义按键、键盘背光、触控板与音频控制。",
        "cleaner" => "按需勾选扫描系统与软件垃圾、WinSxS 诊断修复与冗余驱动清理。",
        "drivers" => "BIOS 与官方驱动检测更新及本机驱动一键备份。",
        "system" => "开机自启、电脑管家接管策略、外观主题、托盘定制与诊断。",
        _ => return None,
    };
    Some(text.to_string())
}

fn short_name(text: &str) -> String {
    match text.find(|c| matches!(c, '(' | ':' | '·' | '（' | '：')) {
        Some(idx) if idx > 0 => text[..idx].trim().to_string(),
        _ => text.trim().to_string(),
    }
}

fn is_dgpu_inactive(state: &str) -> bool {
    state.eq_ignore_ascii_case("sleeping")
        || state.eq_ignore_ascii_case("notpresent")
        || state.eq_ignore_ascii_case("not_present")
}

fn home_tip(s: &AppSnapshot) -> String {
    let charge_off = s.charge.current.as_deref().or(s.charge.chosen.as_deref()) == Some("Off");
    if charge_off {
        return t("The charge limit is off. If the laptop is plugged in most of the day, Home (40–70%) is kinder to the battery.");
    }
    if let Some(info) = &s.display.info {
        if !s.power.plugged_in
            && !s.display.auto_rate
            && info.highest_hz > 60
            && info.current_hz == Some(info.highest_hz)
        {
            return t("You're on battery at the highest refresh rate. Auto drops to 60 Hz on battery and saves power.");
        }
    }
    let tips = [
        "Left-click the tray icon for this window, right-click it for the quick menu.",
        "Going to reinstall Windows? Back up your drivers on the Drivers page first.",
        "On Auto, the keyboard light turns on in the dark and off in bright light, by itself.",
        "sRGB shows websites and photos as intended; P3 is wider, for photo and video work.",
        "Knock twice on the touchpad with a knuckle to save a screenshot to Pictures\\Screenshots.",
    ];
    let day = chrono::Local::now().ordinal() as usize;
    t(tips[day % tips.len()])
}

pub(super) fn section_title(title: &str) -> View {
    TextBlock::new()
        .text(title.to_string())
        .font_size(14.5)
        .font_weight(FontWeight::SEMI_BOLD)
        .margin(Thickness::new(0.0, 8.0, 0.0, 0.0))
        .into()
}

pub(super) fn grouped_card(children: Vec<View>) -> View {
    Border::new()
        .background(Brush::Theme(ThemeBrush::CardBackground))
        .border_brush(Brush::Theme(ThemeBrush::CardStroke))
        .border_thickness(Thickness::uniform(1.0))
        .corner_radius(8.0)
        .content(StackPanel::new().children(children))
        .into()
}

pub(super) fn grouped_card_with_dividers(rows: Vec<View>, c: UiColors) -> View {
    let mut children = Vec::with_capacity(rows.len() * 2);
    for (idx, row) in rows.into_iter().enumerate() {
        if idx > 0 {
            children.push(Border::new().height(1.0).background(c.divider).into());
        }
        children.push(row);
    }
    grouped_card(children)
}

pub(super) fn choice_row(
    title: &str,
    secondary: Option<&str>,
    selected: bool,
    c: UiColors,
    on_click: Callback<()>,
) -> View {
    let radio: View = if selected {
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

    let text_col: View = if let Some(sub) = secondary {
        StackPanel::new()
            .spacing(2.0)
            .vertical_alignment(VerticalAlignment::Center)
            .grid_column(1)
            .children((
                TextBlock::new().text(title.to_string()).font_size(14.0),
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
            .grid_column(1)
            .into()
    };

    Border::new()
        .pointer_cursor(InputSystemCursorShape::Hand)
        .content(
            Button::new()
                .style(ButtonStyle::Subtle)
                .horizontal_alignment(HorizontalAlignment::Stretch)
                .horizontal_content_alignment(HorizontalAlignment::Stretch)
                .padding(Thickness::new(18.0, 13.0, 18.0, 13.0))
                .on_click(on_click)
                .content(
                    Grid::new()
                        .columns([GridLength::Auto, GridLength::Star(1.0)])
                        .column_spacing(14.0)
                        .children((radio, text_col)),
                ),
        )
        .into()
}

pub(super) fn toggle_row(
    glyph: Option<&str>,
    title: &str,
    secondary: Option<&str>,
    is_on: bool,
    enabled: bool,
    c: UiColors,
    on_toggled: Callback<bool>,
) -> View {
    let text_col: View = if let Some(sub) = secondary {
        StackPanel::new()
            .spacing(2.0)
            .vertical_alignment(VerticalAlignment::Center)
            .children((
                TextBlock::new().text(title.to_string()).font_size(14.0),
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

    let left_content: View = if let Some(g) = glyph {
        Grid::new()
            .columns([GridLength::Auto, GridLength::Star(1.0)])
            .column_spacing(14.0)
            .grid_column(0)
            .children((
                FontIcon::new()
                    .glyph(g)
                    .font_size(18.0)
                    .foreground(c.secondary)
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(0),
                Border::new().grid_column(1).content(text_col),
            ))
            .into()
    } else {
        Border::new().grid_column(0).content(text_col).into()
    };

    Border::new()
        .padding(Thickness::new(18.0, 12.0, 18.0, 12.0))
        .content(
            Grid::new()
                .columns([GridLength::Star(1.0), GridLength::Auto])
                .column_spacing(16.0)
                .children((
                    left_content,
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

pub(super) fn action_row(
    glyph: Option<&str>,
    title: &str,
    secondary: Option<&str>,
    value: Option<&str>,
    c: UiColors,
    on_click: Callback<()>,
) -> View {
    let text_col: View = if let Some(sub) = secondary {
        StackPanel::new()
            .spacing(2.0)
            .vertical_alignment(VerticalAlignment::Center)
            .children((
                TextBlock::new().text(title.to_string()).font_size(14.0),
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

    let left_content: View = if let Some(g) = glyph {
        Grid::new()
            .columns([GridLength::Auto, GridLength::Star(1.0)])
            .column_spacing(14.0)
            .grid_column(0)
            .children((
                FontIcon::new()
                    .glyph(g)
                    .font_size(18.0)
                    .foreground(c.secondary)
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(0),
                Border::new().grid_column(1).content(text_col),
            ))
            .into()
    } else {
        Border::new().grid_column(0).content(text_col).into()
    };

    let right_content: View = if let Some(v) = value {
        StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(10.0)
            .vertical_alignment(VerticalAlignment::Center)
            .grid_column(1)
            .children((
                TextBlock::new()
                    .text(v.to_string())
                    .font_size(13.0)
                    .foreground(c.secondary)
                    .vertical_alignment(VerticalAlignment::Center),
                FontIcon::new()
                    .glyph("\u{E76C}")
                    .font_size(12.0)
                    .foreground(c.tertiary)
                    .vertical_alignment(VerticalAlignment::Center),
            ))
            .into()
    } else {
        FontIcon::new()
            .glyph("\u{E76C}")
            .font_size(12.0)
            .foreground(c.tertiary)
            .vertical_alignment(VerticalAlignment::Center)
            .grid_column(1)
            .into()
    };

    Border::new()
        .pointer_cursor(InputSystemCursorShape::Hand)
        .content(
            Button::new()
                .style(ButtonStyle::Subtle)
                .horizontal_alignment(HorizontalAlignment::Stretch)
                .horizontal_content_alignment(HorizontalAlignment::Stretch)
                .padding(Thickness::new(18.0, 13.0, 18.0, 13.0))
                .on_click(on_click)
                .content(
                    Grid::new()
                        .columns([GridLength::Star(1.0), GridLength::Auto])
                        .column_spacing(12.0)
                        .children((left_content, right_content)),
                ),
        )
        .into()
}

pub(super) fn info_row(
    glyph: Option<&str>,
    title: &str,
    secondary: Option<&str>,
    value: Option<&str>,
    c: UiColors,
) -> View {
    let text_col: View = if let Some(sub) = secondary {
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
            .text_wrapping(TextWrapping::Wrap)
            .vertical_alignment(VerticalAlignment::Center)
            .into()
    };

    let left_content: View = if let Some(g) = glyph {
        Grid::new()
            .columns([GridLength::Auto, GridLength::Star(1.0)])
            .column_spacing(14.0)
            .grid_column(0)
            .children((
                FontIcon::new()
                    .glyph(g)
                    .font_size(18.0)
                    .foreground(c.secondary)
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(0),
                Border::new().grid_column(1).content(text_col),
            ))
            .into()
    } else {
        Border::new().grid_column(0).content(text_col).into()
    };

    let inner: View = if let Some(v) = value {
        Grid::new()
            .columns([GridLength::Star(1.0), GridLength::Auto])
            .column_spacing(12.0)
            .children((
                left_content,
                TextBlock::new()
                    .text(v.to_string())
                    .font_size(14.0)
                    .foreground(c.secondary)
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(1),
            ))
            .into()
    } else {
        left_content
    };

    Border::new()
        .padding(Thickness::new(18.0, 13.0, 18.0, 13.0))
        .content(inner)
        .into()
}

fn combo_row(
    title: &str,
    items: Vec<String>,
    selected: Option<usize>,
    on_changed: Callback<Option<usize>>,
) -> View {
    combo_row_width(title, items, selected, 140.0, on_changed)
}

pub(super) fn combo_row_width(
    title: &str,
    items: Vec<String>,
    selected: Option<usize>,
    combo_width: f64,
    on_changed: Callback<Option<usize>>,
) -> View {
    Border::new()
        .padding(Thickness::new(18.0, 10.0, 18.0, 10.0))
        .content(
            Grid::new()
                .columns([GridLength::Star(1.0), GridLength::Auto])
                .column_spacing(16.0)
                .children((
                    TextBlock::new()
                        .text(title.to_string())
                        .font_size(14.0)
                        .vertical_alignment(VerticalAlignment::Center)
                        .grid_column(0),
                    ComboBox::new()
                        .width(combo_width)
                        .horizontal_alignment(HorizontalAlignment::Right)
                        .items_source(items)
                        .selected_index(selected)
                        .on_selection_changed(on_changed)
                        .grid_column(1),
                )),
        )
        .into()
}

fn quick_tile(
    glyph: &str,
    label: &str,
    value: &str,
    is_toggle: bool,
    col: i32,
    row: i32,
    c: UiColors,
    on_click: Callback<()>,
) -> View {
    let sign = if is_toggle { "\u{E8AB}" } else { "\u{E76C}" };
    Border::new()
        .pointer_cursor(InputSystemCursorShape::Hand)
        .background(Brush::Theme(ThemeBrush::CardBackground))
        .border_brush(Brush::Theme(ThemeBrush::CardStroke))
        .border_thickness(Thickness::uniform(1.0))
        .corner_radius(8.0)
        .grid_column(col)
        .grid_row(row)
        .content(
            Button::new()
                .style(ButtonStyle::Subtle)
                .horizontal_alignment(HorizontalAlignment::Stretch)
                .horizontal_content_alignment(HorizontalAlignment::Stretch)
                .padding(Thickness::new(18.0, 14.0, 18.0, 14.0))
                .on_click(on_click)
                .content(
                    Grid::new()
                        .columns([GridLength::Auto, GridLength::Star(1.0), GridLength::Auto])
                        .column_spacing(16.0)
                        .children((
                            FontIcon::new()
                                .glyph(glyph)
                                .font_size(20.0)
                                .foreground(c.accent)
                                .vertical_alignment(VerticalAlignment::Center)
                                .grid_column(0),
                            StackPanel::new()
                                .spacing(2.0)
                                .grid_column(1)
                                .children((
                                    TextBlock::new()
                                        .text(label.to_string())
                                        .font_size(13.0)
                                        .foreground(c.secondary),
                                    TextBlock::new()
                                        .text(value.to_string())
                                        .font_size(15.0)
                                        .font_weight(FontWeight::SEMI_BOLD),
                                )),
                            FontIcon::new()
                                .glyph(sign)
                                .font_size(13.0)
                                .foreground(c.tertiary)
                                .vertical_alignment(VerticalAlignment::Center)
                                .grid_column(2),
                        )),
                ),
        )
        .into()
}

fn hw_cell(glyph: &str, title: &str, value: &str, col: i32, row: i32, c: UiColors) -> View {
    Border::new()
        .pointer_cursor(InputSystemCursorShape::Hand)
        .background(Brush::Theme(ThemeBrush::CardBackground))
        .border_brush(Brush::Theme(ThemeBrush::CardStroke))
        .border_thickness(Thickness::uniform(1.0))
        .corner_radius(8.0)
        .padding(Thickness::new(20.0, 16.0, 16.0, 16.0))
        .grid_column(col)
        .grid_row(row)
        .content(
            Grid::new()
                .columns([GridLength::Auto, GridLength::Star(1.0)])
                .column_spacing(14.0)
                .children((
                    FontIcon::new()
                        .glyph(glyph)
                        .font_size(18.0)
                        .foreground(c.secondary)
                        .vertical_alignment(VerticalAlignment::Center)
                        .grid_column(0),
                    StackPanel::new()
                        .spacing(4.0)
                        .grid_column(1)
                        .children((
                            TextBlock::new()
                                .text(title.to_string())
                                .font_size(13.0)
                                .foreground(c.secondary),
                            TextBlock::new()
                                .text(value.to_string())
                                .font_size(16.0)
                                .font_weight(FontWeight::SEMI_BOLD),
                        )),
                )),
        )
        .into()
}


#[allow(dead_code)]
pub(super) fn stepper_row(
    title: &str,
    secondary: Option<&str>,
    value: &str,
    can_dec: bool,
    can_inc: bool,
    c: UiColors,
    on_dec: Callback<()>,
    on_inc: Callback<()>,
) -> View {
    let text_col: View = if let Some(sub) = secondary {
        StackPanel::new()
            .spacing(2.0)
            .vertical_alignment(VerticalAlignment::Center)
            .grid_column(0)
            .children((
                TextBlock::new().text(title.to_string()).font_size(14.0),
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
            .grid_column(0)
            .into()
    };

    let controls = StackPanel::new()
        .orientation(Orientation::Horizontal)
        .spacing(8.0)
        .vertical_alignment(VerticalAlignment::Center)
        .grid_column(1)
        .children((
            Border::new().pointer_cursor(InputSystemCursorShape::Hand).content(
                Button::new()
                    .width(34.0)
                    .height(30.0)
                    .is_enabled(can_dec)
                    .content("−")
                    .on_click(on_dec),
            ),
            TextBlock::new()
                .text(value.to_string())
                .font_size(13.0)
                .font_weight(FontWeight::SEMI_BOLD)
                .min_width(64.0)
                .text_alignment(TextAlignment::Center)
                .vertical_alignment(VerticalAlignment::Center),
            Border::new().pointer_cursor(InputSystemCursorShape::Hand).content(
                Button::new()
                    .width(34.0)
                    .height(30.0)
                    .is_enabled(can_inc)
                    .content("+")
                    .on_click(on_inc),
            ),
        ));

    Grid::new()
        .margin(Thickness::new(18.0, 10.0, 18.0, 10.0))
        .columns([GridLength::Star(1.0), GridLength::Auto])
        .column_spacing(12.0)
        .children((text_col, controls))
        .into()
}


#[allow(dead_code)]
pub(super) fn dimmed_card(rows: Vec<View>, enabled: bool, c: UiColors) -> View {
    let mut children = Vec::with_capacity(rows.len() * 2);
    for (idx, row) in rows.into_iter().enumerate() {
        if idx > 0 {
            children.push(Border::new().height(1.0).background(c.divider).into());
        }
        children.push(row);
    }
    Border::new()
        .background(Brush::Theme(ThemeBrush::CardBackground))
        .border_brush(Brush::Theme(ThemeBrush::CardStroke))
        .border_thickness(Thickness::uniform(1.0))
        .corner_radius(8.0)
        .opacity(if enabled { 1.0 } else { 0.45 })
        .content(StackPanel::new().children(children))
        .into()
}

pub(super) fn button_row(
    title: &str,
    secondary: Option<&str>,
    btn_label: &str,
    enabled: bool,
    c: UiColors,
    on_click: Callback<()>,
) -> View {
    let text_col: View = if let Some(sub) = secondary {
        StackPanel::new()
            .spacing(2.0)
            .vertical_alignment(VerticalAlignment::Center)
            .grid_column(0)
            .children((
                TextBlock::new().text(title.to_string()).font_size(14.0),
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
            .grid_column(0)
            .into()
    };

    let btn = Border::new()
        .pointer_cursor(InputSystemCursorShape::Hand)
        .vertical_alignment(VerticalAlignment::Center)
        .grid_column(1)
        .content(
            Button::new()
                .min_width(96.0)
                .height(32.0)
                .is_enabled(enabled)
                .content(btn_label.to_string())
                .on_click(on_click),
        );

    Grid::new()
        .margin(Thickness::new(18.0, 11.0, 18.0, 11.0))
        .columns([GridLength::Star(1.0), GridLength::Auto])
        .column_spacing(12.0)
        .children((text_col, btn))
        .into()
}

#[cfg(test)]
mod tests {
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
}
