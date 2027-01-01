use crate::features::{
    charge_limit, devices, display, hotkeys, keep_awake, memory_trim, schedule, touchpad,
};
use crate::hardware::privileged;
use crate::i18n::{t, tf};
use crate::maintenance::{autostart, installer};
use crate::native::{registry, win32};
use crate::state::collect_snapshot;
#[cfg(feature = "ui-winui")]
use crate::ui::main_window::{MainInput, MainWindow};
use crate::ui::osd_window;
#[cfg(feature = "ui-winui")]
use crate::ui::setup_window::{SetupInput, SetupMode, SetupWindow};
use crate::ui::tray_menu;
#[cfg(feature = "ui-winui")]
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{
    RegisterPowerSettingNotification, UnregisterPowerSettingNotification, HPOWERNOTIFY,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NIM_SETVERSION, NIN_SELECT, NOTIFYICONDATAW, NOTIFYICONDATAW_0,
    NOTIFYICON_VERSION_4,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ChangeWindowMessageFilterEx, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyWindow,
    DispatchMessageW, FindWindowW, GetMessageW, GetSystemMetrics, KillTimer, LoadImageW,
    PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SendMessageTimeoutW,
    SetTimer, TranslateMessage, HICON, IMAGE_ICON, LR_LOADFROMFILE, MSG, MSGFLT_ALLOW,
    SMTO_ABORTIFHUNG, SMTO_ERRORONEXIT, SM_CXSMICON, SM_CYSMICON, WM_CONTEXTMENU, WM_COPYDATA,
    WM_DESTROY, WM_LBUTTONUP, WM_MBUTTONUP, WM_MOUSEMOVE, WM_POWERBROADCAST, WM_RBUTTONUP,
    WM_SETTINGCHANGE, WM_TIMER, WM_USER, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
};
#[cfg(feature = "ui-winui")]
use windows_reactor::*;

const WM_APP_TRAY: u32 = WM_USER + 1;
const WM_APP_SHOW_MAIN: u32 = WM_USER + 10;
const WM_APP_REFRESH: u32 = WM_USER + 11;
const WM_APP_SHOW_OSD: u32 = WM_USER + 13;
const WM_APP_QUIT: u32 = WM_USER + 14;
const WM_APP_TOOLTIP: u32 = WM_USER + 15;
const WM_APP_BLACK_CURTAIN: u32 = WM_USER + 16;
#[cfg(feature = "ui-winui")]
const WM_APP_UI_SHOW: u32 = WM_USER + 17;
#[cfg(feature = "ui-winui")]
const WM_APP_UI_REFRESH: u32 = WM_USER + 18;
const WM_APP_POPUP_REFRESH: u32 = WM_USER + 21; // WM_USER + 19 is auto_theme::tray::LOCATION_READY_MSG
#[cfg(feature = "ui-winui")]
const WM_APP_MENU_SYNC: u32 = WM_USER + 20;
const WM_APP_RESTART_TRAY: u32 = WM_USER + 22;
const WM_APP_RESTART_READY: u32 = WM_USER + 23;
const WM_APP_UI_ONLY_REFRESH: u32 = WM_USER + 24;
const WM_APP_GAME_SESSION_CHANGED: u32 = WM_USER + 25;
const WM_APP_GAME_CONFIG_SYNC: u32 = WM_USER + 26;

static TRAY_RESTARTING: AtomicBool = AtomicBool::new(false);
thread_local! {
    static TRAY_RESTART_READY: std::cell::RefCell<Option<win32::TrayRestartReady>> = const { std::cell::RefCell::new(None) };
    static TRAY_RESTART_ICON_RETRIES: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

const TIMER_SCHEDULE: usize = 1;
const TIMER_IDLE_TRIM: usize = 2;
const TIMER_TRAY_RETRY: usize = 3;
#[cfg(feature = "ui-winui")]
const TIMER_TOOLTIP: usize = 6; // 5 is auto_theme::tray::TIMER_ID
#[cfg(feature = "ui-winui")]
const TOOLTIP_CHECK_MS: u32 = 1_000;
#[cfg(feature = "ui-winui")]
const TOOLTIP_IDLE_AC_MS: u64 = 30_000;
#[cfg(feature = "ui-winui")]
const TOOLTIP_IDLE_DC_MS: u64 = 60_000;
const TRAY_ICON_ID: u32 = 1;
const COPYDATA_OSD_MAGIC: usize = 0x4D44_4F53;

static WINDOW_ONLY_MODE: AtomicBool = AtomicBool::new(false);
static TRAY_MODE: AtomicBool = AtomicBool::new(false);
static REACTOR_TRAY_ACTIVE: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "ui-winui")]
static PENDING_BOOT_SHOW: AtomicBool = AtomicBool::new(false);
static MSG_HWND: AtomicIsize = AtomicIsize::new(0);
#[cfg(feature = "ui-winui")]
static UI_HWND: AtomicIsize = AtomicIsize::new(0);
static TASKBAR_CREATED_MSG: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static TRAY_ICON_HANDLE: AtomicIsize = AtomicIsize::new(0);
static WTS_MODULE_HANDLE: AtomicIsize = AtomicIsize::new(0);
static MENU_OPEN: AtomicBool = AtomicBool::new(false);
static TRAY_TRIM_BUSY: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "ui-winui")]
static TIMER_TOOLTIP_ARMED: AtomicBool = AtomicBool::new(false);
static TIMER_SCHEDULE_TARGET_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static SESSION_LOCKED: AtomicBool = AtomicBool::new(false);
static DISPLAY_OFF: AtomicBool = AtomicBool::new(false);
const TRAY_MIDDLE_TRIM_KEY: &str = "App.TrayMiddleClickTrim";

const GUID_ACDC_POWER_SOURCE: windows::core::GUID =
    windows::core::GUID::from_u128(0x5d3e9a59_e9d5_4b00_a6bd_ff34ff516548);
const GUID_POWERSCHEME_PERSONALITY: windows::core::GUID =
    windows::core::GUID::from_u128(0x245d8541_3943_4422_b025_13a784f679b7);
const GUID_POWER_SAVING_STATUS: windows::core::GUID =
    windows::core::GUID::from_u128(0xe00958c0_c213_4ace_ac77_fecced20ee20);
const GUID_BATTERY_PERCENTAGE_REMAINING: windows::core::GUID =
    windows::core::GUID::from_u128(0xa7ad8041_b45a_4cae_87a3_eecbb468a9e1);
const GUID_CONSOLE_DISPLAY_STATE: windows::core::GUID =
    windows::core::GUID::from_u128(0x6fe69556_704a_47a0_8f24_c28d936fda47);

#[repr(C)]
struct PowerBroadcastSetting {
    power_setting: windows::core::GUID,
    data_length: u32,
    data: [u8; 1],
}

static LOW_BATT_NOTIFIED: Mutex<bool> = Mutex::new(false);
static FULL_BATT_NOTIFIED: Mutex<bool> = Mutex::new(false);
static POWER_NOTIFIES: Mutex<Vec<isize>> = Mutex::new(Vec::new());
static TRAY_EVENTS: Mutex<Option<win32::NamedEventGroup>> = Mutex::new(None);
#[cfg(feature = "ui-winui")]
static UI_EVENTS: Mutex<Option<win32::NamedEventGroup>> = Mutex::new(None);
static PENDING_TOOLTIP: Mutex<Option<String>> = Mutex::new(None);
static LAST_TOOLTIP_TEXT: Mutex<Option<String>> = Mutex::new(None);
static LAST_TIP_POLL: Mutex<Option<std::time::Instant>> = Mutex::new(None);
#[cfg(feature = "ui-winui")]
static LAST_REACTOR_MENU_ENTRIES: Mutex<Option<Vec<tray_menu::TrayEntry>>> = Mutex::new(None);

#[derive(Clone, Debug)]
pub enum LaunchMode {
    Tray,
    Window(Option<String>),
    Setup,
}

pub fn is_window_only_mode() -> bool {
    WINDOW_ONLY_MODE.load(Ordering::SeqCst)
}

pub fn run(mode: LaunchMode) {
    match mode {
        LaunchMode::Setup => {
            #[cfg(feature = "ui-winui")]
            {
                let setup_mode = if installer::is_installed() {
                    SetupMode::Update
                } else {
                    SetupMode::Install
                };
                if let Err(e) = App::run_application::<SetupOnlyApp>(setup_mode) {
                    eprintln!("MagicDeck setup windows-reactor error: {e}");
                }
            }
        }
        LaunchMode::Window(page) => {
            WINDOW_ONLY_MODE.store(true, Ordering::SeqCst);
            #[cfg(feature = "ui-winui")]
            if let Err(e) = App::run_application::<WindowOnlyApp>(page.clone()) {
                crate::maintenance::logger::error(&format!("windows-reactor UI error: {e}"));
                eprintln!("MagicDeck windows-reactor error: {e}");
            }
            keep_awake::shutdown_host();
        }
        LaunchMode::Tray => {
            TRAY_MODE.store(true, Ordering::SeqCst);
            apply_early_boot_hardware_defaults();
            run_tray_daemon(None);
        }
    }
}

#[cfg(feature = "ui-winui")]
#[derive(Clone, Debug)]
enum SetupOnlyMsg {
    Exit,
}

/// Standalone installer/updater host: never runs background watchers or tray icon.
#[cfg(feature = "ui-winui")]
struct SetupOnlyApp {
    mode: SetupMode,
    icon_path: PathBuf,
    logo_path: PathBuf,
}

#[cfg(feature = "ui-winui")]
impl Application for SetupOnlyApp {
    type Input = SetupMode;
    type Message = SetupOnlyMsg;

    fn create(mode: &SetupMode, ctx: &ApplicationContext<Self>) -> Self {
        let icon_path = ensure_tray_icon_file();
        let logo_path = ensure_app_logo_file(&icon_path);
        ctx.show_window("setup");
        Self {
            mode: *mode,
            icon_path,
            logo_path,
        }
    }

    fn update(&mut self, msg: SetupOnlyMsg, _ctx: &ApplicationContext<Self>) {
        match msg {
            SetupOnlyMsg::Exit => unsafe {
                let _ = windows::Win32::System::Threading::TerminateProcess(
                    windows::Win32::System::Threading::GetCurrentProcess(),
                    0,
                );
            },
        }
    }

    fn view(&self, _input: &SetupMode, ctx: &ApplicationViewContext<Self>) -> ApplicationView {
        ApplicationView::new().window::<SetupWindow>(
            "setup",
            SetupInput {
                mode: self.mode,
                icon_path: self.icon_path.clone(),
                logo_path: self.logo_path.clone(),
                on_exit: ctx.message(SetupOnlyMsg::Exit),
            },
        )
    }
}

#[cfg(feature = "ui-winui")]
#[derive(Clone, Debug)]
enum WindowMsg {
    Show(Option<String>),
    RefreshFromTray,
    NotifyTrayRefresh,
    OpenUninstall,
    Exit,
}

#[cfg(feature = "ui-winui")]
thread_local! {
    static UI_SENDER: RefCell<Option<LocalSender<WindowMsg>>> = const { RefCell::new(None) };
}

#[cfg(feature = "ui-winui")]
fn send_ui(msg: WindowMsg) {
    UI_SENDER.with(|s| {
        if let Some(tx) = s.borrow().as_ref() {
            let _ = tx.send(msg);
        }
    });
}

/// On-demand WinUI 3 host (`MagicDeck.exe --window`). Exits completely when closed so
/// WinUI 3 / XAML / DXGI memory returns 100% to Windows while `--tray` stays lean.
#[cfg(feature = "ui-winui")]
struct WindowOnlyApp {
    icon_path: PathBuf,
    logo_path: PathBuf,
    start_page: Option<String>,
    nav_seq: u64,
    refresh_seq: u64,
}

#[cfg(feature = "ui-winui")]
impl Application for WindowOnlyApp {
    type Input = Option<String>;
    type Message = WindowMsg;

    fn create(page: &Option<String>, ctx: &ApplicationContext<Self>) -> Self {
        UI_SENDER.with(|s| *s.borrow_mut() = Some(ctx.sender()));
        let icon_path = ensure_tray_icon_file();
        let logo_path = ensure_app_logo_file(&icon_path);
        win32::set_efficiency_mode(false);
        init_ui_ipc_bridge();
        let initial = crate::runtime::launch::consume_initial_page(page.clone());
        ctx.show_window("main");
        Self {
            icon_path,
            logo_path,
            start_page: initial,
            nav_seq: 0,
            refresh_seq: 1,
        }
    }

    fn update(&mut self, msg: WindowMsg, ctx: &ApplicationContext<Self>) {
        match msg {
            WindowMsg::Show(page) => {
                win32::set_efficiency_mode(false);
                if page.is_some() {
                    self.start_page = page;
                    self.nav_seq += 1;
                }
                self.refresh_seq += 1;
                ctx.show_window("main");
                crate::ui::main_window::focus_live();
            }
            WindowMsg::RefreshFromTray => {
                crate::ui::main_window::notify_external_refresh();
            }
            WindowMsg::NotifyTrayRefresh => {
                win32::signal_show_event("Local\\MagicDeckRefresh");
            }
            WindowMsg::OpenUninstall => {
                ctx.show_window("setup");
            }
            WindowMsg::Exit => {
                win32::signal_show_event("Local\\MagicDeckHudPreviewOff");
                crate::features::cleaner::request_cancel();
                crate::features::cleaner::wait_for_active_writes(std::time::Duration::from_secs(6));
                if let Ok(mut g) = UI_EVENTS.lock() {
                    g.take();
                }
                unsafe {
                    let _ = windows::Win32::System::Threading::TerminateProcess(
                        windows::Win32::System::Threading::GetCurrentProcess(),
                        0,
                    );
                }
            }
        }
    }

    fn view(&self, _input: &Option<String>, ctx: &ApplicationViewContext<Self>) -> ApplicationView {
        ApplicationView::new()
            .window::<MainWindow>(
                "main",
                MainInput {
                    refresh_seq: self.refresh_seq,
                    nav_seq: self.nav_seq,
                    start_page: self.start_page.clone(),
                    icon_path: self.icon_path.clone(),
                    logo_path: self.logo_path.clone(),
                    on_refresh: ctx.message(WindowMsg::NotifyTrayRefresh),
                    on_open_uninstall: ctx.message(WindowMsg::OpenUninstall),
                },
            )
            .window::<SetupWindow>(
                "setup",
                SetupInput {
                    mode: SetupMode::Uninstall,
                    icon_path: self.icon_path.clone(),
                    logo_path: self.logo_path.clone(),
                    on_exit: ctx.message(WindowMsg::Exit),
                },
            )
    }
}

#[cfg(feature = "ui-winui")]
fn init_ui_ipc_bridge() {
    let cls = w!("MagicDeckUiBridge");
    let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
    let wc = WNDCLASSW {
        lpfnWndProc: Some(ui_bridge_wnd_proc),
        hInstance: hinst.into(),
        lpszClassName: cls,
        ..Default::default()
    };
    unsafe {
        RegisterClassW(&wc);
    }
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            cls,
            w!("MagicDeckUiBridge"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            hinst,
            None,
        )
    }
    .unwrap_or_default();
    let hwnd_raw = hwnd.0 as isize;
    UI_HWND.store(hwnd_raw, Ordering::SeqCst);

    let group = win32::wait_for_named_events(vec![
        (
            "Local\\MagicDeckUiShow",
            Box::new(move || unsafe {
                let _ = PostMessageW(
                    HWND(hwnd_raw as *mut _),
                    WM_APP_UI_SHOW,
                    WPARAM(0),
                    LPARAM(0),
                );
            }),
        ),
        (
            "Local\\MagicDeckUiRefresh",
            Box::new(move || unsafe {
                let _ = PostMessageW(
                    HWND(hwnd_raw as *mut _),
                    WM_APP_UI_REFRESH,
                    WPARAM(0),
                    LPARAM(0),
                );
            }),
        ),
        (
            "Local\\MagicDeckUiQuit",
            Box::new(move || unsafe {
                let _ = PostMessageW(HWND(hwnd_raw as *mut _), WM_APP_QUIT, WPARAM(0), LPARAM(0));
            }),
        ),
        (
            "Local\\MagicDeckQuit",
            Box::new(move || unsafe {
                // Local\MagicDeckQuit is auto-reset; if UI won the signal, relay to tray too.
                let _ = win32::signal_show_event("Local\\MagicDeckTrayQuit");
                let _ = PostMessageW(HWND(hwnd_raw as *mut _), WM_APP_QUIT, WPARAM(0), LPARAM(0));
            }),
        ),
    ]);
    if let Ok(mut slot) = UI_EVENTS.lock() {
        *slot = group;
    }
}

#[cfg(feature = "ui-winui")]
unsafe extern "system" fn ui_bridge_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_APP_UI_SHOW => {
            let pending = crate::runtime::launch::take_pending_page();
            send_ui(WindowMsg::Show(pending));
            LRESULT(0)
        }
        WM_APP_UI_REFRESH => {
            send_ui(WindowMsg::RefreshFromTray);
            LRESULT(0)
        }
        WM_APP_SHOW_OSD => {
            osd_window::flush_pending();
            LRESULT(0)
        }
        WM_APP_QUIT => {
            send_ui(WindowMsg::Exit);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

pub fn notify_refresh() {
    if TRAY_MODE.load(Ordering::Relaxed) {
        let h = MSG_HWND.load(Ordering::SeqCst);
        if h != 0 {
            unsafe {
                let _ = PostMessageW(HWND(h as *mut _), WM_APP_REFRESH, WPARAM(0), LPARAM(0));
            }
        }
    } else if WINDOW_ONLY_MODE.load(Ordering::Relaxed) {
        win32::signal_show_event("Local\\MagicDeckRefresh");
        #[cfg(feature = "ui-winui")]
        send_ui(WindowMsg::RefreshFromTray);
    }
}

/// Dedicated lightweight notification for popup blocker edits so they never
/// reload unrelated watchers, timers, or the Game HUD.
pub fn notify_popup_refresh() {
    if TRAY_MODE.load(Ordering::Relaxed) {
        let h = MSG_HWND.load(Ordering::SeqCst);
        if h != 0 {
            unsafe {
                let _ = PostMessageW(
                    HWND(h as *mut _),
                    WM_APP_POPUP_REFRESH,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    } else if WINDOW_ONLY_MODE.load(Ordering::Relaxed) {
        win32::signal_show_event("Local\\MagicDeckPopupRefresh");
    }
}

/// Directed refresh for UI/menu updates only; never reloads watchers, GPU OC, or Game HUD.
pub fn notify_ui_refresh_only() {
    if TRAY_MODE.load(Ordering::Relaxed) {
        let h = MSG_HWND.load(Ordering::SeqCst);
        if h != 0 {
            unsafe {
                let _ = PostMessageW(
                    HWND(h as *mut _),
                    WM_APP_UI_ONLY_REFRESH,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    } else if WINDOW_ONLY_MODE.load(Ordering::Relaxed) {
        win32::signal_show_event("Local\\MagicDeckUiRefresh");
        #[cfg(feature = "ui-winui")]
        send_ui(WindowMsg::RefreshFromTray);
    }
}

/// Directed notification when a game session starts or ends so timers and UI stay in sync.
pub fn notify_game_session_changed() {
    if TRAY_MODE.load(Ordering::Relaxed) {
        let h = MSG_HWND.load(Ordering::SeqCst);
        if h != 0 {
            unsafe {
                let _ = PostMessageW(
                    HWND(h as *mut _),
                    WM_APP_GAME_SESSION_CHANGED,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }
}

/// Directed notification when game-mode configuration changes.
pub fn notify_game_config_sync() {
    if TRAY_MODE.load(Ordering::Relaxed) {
        let h = MSG_HWND.load(Ordering::SeqCst);
        if h != 0 {
            unsafe {
                let _ = PostMessageW(
                    HWND(h as *mut _),
                    WM_APP_GAME_CONFIG_SYNC,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    } else if WINDOW_ONLY_MODE.load(Ordering::Relaxed) {
        win32::signal_show_event("Local\\MagicDeckGameSync");
        #[cfg(feature = "ui-winui")]
        send_ui(WindowMsg::RefreshFromTray);
    }
}

/// Called by the UI worker. The supervisor lives independently of this observer.
#[cfg(feature = "ui-winui")]
pub(crate) fn request_tray_restart() -> Result<win32::TrayRestartOutcome, String> {
    let request = win32::TrayRestartRequest::create()?;
    let supervisor = if win32::signal_show_event(win32::TRAY_RESTART_EVENT) {
        None
    } else {
        if win32::is_single_instance_running(win32::TRAY_INSTANCE_MUTEX) {
            return Err("当前托盘暂时无法接收交接请求，请稍后重试".into());
        }
        Some(
            request
                .start_supervisor(None)
                .map_err(|e| format!("无法启动托盘交接进程：{e}"))?,
        )
    };
    request.wait_for_outcome(supervisor.as_ref())
}

fn prepare_tray_restart() -> bool {
    use crate::maintenance::logger;
    if TRAY_RESTARTING.swap(true, Ordering::SeqCst) {
        return false;
    }
    let request = match win32::TrayRestartRequest::open(None) {
        Ok(request) => request,
        Err(e) => {
            TRAY_RESTARTING.store(false, Ordering::SeqCst);
            logger::warn(&format!("Tray restart request unavailable: {e}"));
            return false;
        }
    };
    if let Err(e) = request.hand_off() {
        let _ = request.report(None);
        TRAY_RESTARTING.store(false, Ordering::SeqCst);
        logger::error(&format!("Failed to hand off tray restart: {e}"));
        osd_window::post_popup(
            osd_window::PopupIcon::Warning,
            "托盘重启失败",
            Some("交接进程未能就绪，当前托盘仍在运行".into()),
            None,
        );
        false
    } else {
        true
    }
}

pub(crate) fn supervise_tray_restart(
    request: win32::TrayRestartRequest,
    predecessor: u32,
) -> Result<(), String> {
    use crate::maintenance::logger;
    use win32::{TrayRestartAttempt, TrayRestartLaunchError};
    let primary = if predecessor == 0 {
        TrayRestartAttempt::Start
    } else {
        TrayRestartAttempt::Replace
    };
    let result = run_tray_restart_attempts(
        primary,
        || {
            if predecessor == 0 {
                Ok(())
            } else {
                request.wait_for_predecessor(predecessor)
            }
        },
        |attempt| {
            request.launch_and_wait(attempt).map_err(|error| {
                let detail = match &error {
                    TrayRestartLaunchError::Failed(e) | TrayRestartLaunchError::Unconfirmed(e) => e,
                };
                logger::warn(&format!("Tray handoff {attempt:?}: {detail}"));
                error
            })
        },
    );
    request
        .report(result.as_ref().ok().copied())
        .map_err(|e| format!("Failed to report tray handoff: {e}"))?;
    let ready = result.map_err(|e| format!("Tray handoff failed: {e}"))?;
    logger::info(&format!("Tray handoff confirmed: {ready:?}"));
    Ok(())
}

fn run_tray_restart_attempts(
    primary: win32::TrayRestartAttempt,
    wait_for_predecessor: impl FnOnce() -> std::io::Result<()>,
    mut launch: impl FnMut(win32::TrayRestartAttempt) -> Result<(), win32::TrayRestartLaunchError>,
) -> std::io::Result<win32::TrayRestartAttempt> {
    use win32::{TrayRestartAttempt::Recover, TrayRestartLaunchError};
    wait_for_predecessor()?;
    match launch(primary) {
        Ok(()) => Ok(primary),
        Err(TrayRestartLaunchError::Unconfirmed(e)) => Err(e),
        Err(TrayRestartLaunchError::Failed(_)) => {
            launch(Recover)
                .map(|()| Recover)
                .map_err(|error| match error {
                    TrayRestartLaunchError::Failed(e) | TrayRestartLaunchError::Unconfirmed(e) => e,
                })
        }
    }
}

pub(crate) fn run_tray_restart(
    attempt: win32::TrayRestartAttempt,
    ready: win32::TrayRestartReady,
) -> Result<(), String> {
    TRAY_RESTART_READY.with(|slot| *slot.borrow_mut() = Some(ready));
    TRAY_MODE.store(true, Ordering::SeqCst);
    if attempt == win32::TrayRestartAttempt::Start {
        apply_early_boot_hardware_defaults();
    } else {
        init_tray_restart_state();
    }
    run_tray_daemon(Some(attempt));
    if tray_restart_needs_ready() {
        Err("Tray process exited before readiness".into())
    } else {
        Ok(())
    }
}

fn tray_restart_needs_ready() -> bool {
    TRAY_RESTART_READY.with(|slot| slot.borrow().is_some())
}

fn signal_tray_restart_ready() {
    if let Some(ready) = TRAY_RESTART_READY.with(|slot| slot.borrow_mut().take()) {
        if let Err(e) = ready.signal() {
            crate::maintenance::logger::error(&format!("Failed to signal tray readiness: {e}"));
            std::process::exit(1);
        }
    }
}

fn post_tray_restart_ready(hwnd: HWND) {
    if tray_restart_needs_ready() {
        if let Err(e) = unsafe { PostMessageW(hwnd, WM_APP_RESTART_READY, WPARAM(0), LPARAM(0)) } {
            crate::maintenance::logger::error(&format!("Failed to queue tray readiness: {e}"));
            std::process::exit(1);
        }
    }
}

fn retry_classic_tray_icon(hwnd: HWND) {
    const MAX_RESTART_ICON_RETRIES: u8 = 12;
    if add_tray_icon(hwnd) {
        post_tray_restart_ready(hwnd);
    } else if tray_restart_needs_ready() {
        let exhausted = TRAY_RESTART_ICON_RETRIES.with(|retries| {
            let count = retries.get() + 1;
            retries.set(count);
            count >= MAX_RESTART_ICON_RETRIES
        });
        if exhausted {
            crate::maintenance::logger::error(
                "Explorer did not register the replacement tray icon",
            );
            cleanup_tray_host(hwnd);
            unsafe {
                PostQuitMessage(1);
            }
        }
    }
}

fn post_menu_sync(hwnd: HWND) {
    if tray_menu::is_dirty() {
        request_menu_refresh_async();
    } else {
        #[cfg(feature = "ui-winui")]
        if REACTOR_TRAY_ACTIVE.load(Ordering::Relaxed) && !hwnd.0.is_null() {
            unsafe {
                let _ = PostMessageW(hwnd, WM_APP_MENU_SYNC, WPARAM(0), LPARAM(0));
            }
        }
        #[cfg(not(feature = "ui-winui"))]
        let _ = hwnd;
    }
}

#[cfg(feature = "ui-winui")]
fn sanitize_reactor_tooltip(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(128));
    let mut units = 0usize;
    for ch in raw.chars() {
        if ch == '\0' {
            continue;
        }
        let len = ch.len_utf16();
        if units + len > 127 {
            break;
        }
        out.push(ch);
        units += len;
    }
    if out.is_empty() {
        "MagicDeck".to_string()
    } else {
        out
    }
}

#[cfg(feature = "ui-winui")]
#[derive(Clone, Debug)]
enum TrayMsg {
    Activate,
    Command(String),
    SetTooltip(String),
    RefreshMenu,
    Restart,
    RestartReady,
}

#[cfg(feature = "ui-winui")]
thread_local! {
    static TRAY_SENDER: RefCell<Option<LocalSender<TrayMsg>>> = const { RefCell::new(None) };
}

#[cfg(feature = "ui-winui")]
fn send_tray_msg(msg: TrayMsg) {
    TRAY_SENDER.with(|s| {
        if let Some(tx) = s.borrow().as_ref() {
            let _ = tx.send(msg);
        }
    });
}

/// Lightweight Reactor root owning the single WinUI 3 `NotifyIcon` and `MenuFlyout`.
/// Main window stays in an on-demand `--window` process.
#[cfg(feature = "ui-winui")]
struct TrayOnlyApp {
    icon_path: PathBuf,
    tooltip: String,
    menu_items: Vec<MenuItem>,
}

#[cfg(feature = "ui-winui")]
impl Application for TrayOnlyApp {
    type Input = PathBuf;
    type Message = TrayMsg;

    fn create(icon_path: &PathBuf, ctx: &ApplicationContext<Self>) -> Self {
        TRAY_SENDER.with(|s| *s.borrow_mut() = Some(ctx.sender()));
        REACTOR_TRAY_ACTIVE.store(true, Ordering::SeqCst);
        // Keep WinUI 3 XAML/DirectComposition threads off EcoQoS and keep XAML pages warm in RAM
        // so right-click MenuFlyout opens stay responsive instead of page-faulting on E-cores.
        win32::set_efficiency_mode(false);
        win32::set_preserve_working_set(true);
        win32::opt_out_thread_efficiency_mode(false);
        init_tray_window(icon_path, false);
        if PENDING_BOOT_SHOW.swap(false, Ordering::SeqCst) {
            open_or_focus_main_window(None);
        }
        std::thread::spawn(|| {
            if !win32::is_elevated() {
                touchpad::reapply();
            }
            touchpad::sync_event_listeners();
            tray_menu::refresh_entries();
            let h = MSG_HWND.load(Ordering::SeqCst);
            if h != 0 {
                unsafe {
                    let _ = PostMessageW(HWND(h as *mut _), WM_APP_MENU_SYNC, WPARAM(0), LPARAM(0));
                }
            }
            // Prime CPU/GPU/RAM tooltip baselines since Reactor NotifyIcon drops WM_MOUSEMOVE.
            spawn_tooltip_refresh_throttled(true);
        });
        let initial_menu = tray_menu::to_reactor_menu_items(&tray_menu::minimal_menu());
        if tray_restart_needs_ready() {
            // Reactor processes this queued message after rendering and registering NotifyIcon.
            let _ = ctx.sender().send(TrayMsg::RestartReady);
        }
        Self {
            icon_path: icon_path.clone(),
            tooltip: "MagicDeck".to_string(),
            menu_items: initial_menu,
        }
    }

    fn update(&mut self, msg: TrayMsg, ctx: &ApplicationContext<Self>) {
        match msg {
            TrayMsg::Activate => open_or_focus_main_window(None),
            TrayMsg::Command(key) => {
                if key.is_empty() {
                    return;
                }
                crate::maintenance::logger::info(&format!("Tray command: {key}"));
                let hwnd = HWND(MSG_HWND.load(Ordering::SeqCst) as *mut _);
                if key == "exit" {
                    let _ = win32::signal_show_event("Local\\MagicDeckUiQuit");
                    cleanup_tray_host(hwnd);
                    TRAY_SENDER.with(|s| *s.borrow_mut() = None);
                    REACTOR_TRAY_ACTIVE.store(false, Ordering::SeqCst);
                    win32::set_preserve_working_set(false);
                    ctx.exit();
                    return;
                }
                handle_tray_cmd(&key, hwnd);
                tray_menu::mark_dirty();
                request_menu_refresh_async();
            }
            TrayMsg::SetTooltip(tip) => {
                let clean = sanitize_reactor_tooltip(&tip);
                if clean != self.tooltip {
                    self.tooltip = clean;
                }
            }
            TrayMsg::RefreshMenu => {
                let next = tray_menu::to_reactor_menu_items(&tray_menu::menu_snapshot());
                if next != self.menu_items {
                    self.menu_items = next;
                }
            }
            TrayMsg::Restart => {
                if !prepare_tray_restart() {
                    return;
                }
                let hwnd = HWND(MSG_HWND.load(Ordering::SeqCst) as *mut _);
                cleanup_tray_host(hwnd);
                TRAY_SENDER.with(|s| *s.borrow_mut() = None);
                REACTOR_TRAY_ACTIVE.store(false, Ordering::SeqCst);
                win32::set_preserve_working_set(false);
                ctx.exit();
            }
            TrayMsg::RestartReady => signal_tray_restart_ready(),
        }
    }

    fn view(&self, _input: &PathBuf, ctx: &ApplicationViewContext<Self>) -> ApplicationView {
        let menu = Menu::new(
            self.menu_items.clone(),
            ctx.callback(|k: Key| TrayMsg::Command(k.as_str().unwrap_or_default().to_string())),
        );
        let icon = NotifyIcon::new(self.icon_path.clone())
            .tooltip(self.tooltip.as_str())
            .on_activate(ctx.callback(|_: ScreenPoint| TrayMsg::Activate))
            .menu(menu);
        ApplicationView::new().notify_icon("tray", icon)
    }
}

pub fn notify_hud_sync() {
    if TRAY_MODE.load(Ordering::Relaxed) {
        crate::ui::game_hud::notify_sync();
    } else if WINDOW_ONLY_MODE.load(Ordering::Relaxed) {
        win32::signal_show_event("Local\\MagicDeckHudSync");
    }
}

pub fn notify_osd() {
    let h = MSG_HWND.load(Ordering::SeqCst);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(HWND(h as *mut _), WM_APP_SHOW_OSD, WPARAM(0), LPARAM(0));
        }
        return;
    }
    if let Ok(tray_hwnd) = unsafe { FindWindowW(w!("MagicDeckTrayHost"), None) } {
        if !tray_hwnd.0.is_null() {
            if let Some(json) = osd_window::take_pending_json() {
                let cds = COPYDATASTRUCT {
                    dwData: COPYDATA_OSD_MAGIC,
                    cbData: json.len() as u32,
                    lpData: json.as_ptr() as *mut _,
                };
                let mut accepted = 0;
                let delivered = unsafe {
                    SendMessageTimeoutW(
                        tray_hwnd,
                        WM_COPYDATA,
                        WPARAM(0),
                        LPARAM(&cds as *const _ as isize),
                        SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT,
                        100,
                        Some(&mut accepted),
                    )
                };
                if delivered.0 != 0 && accepted != 0 {
                    return;
                }
                // A disappearing or busy tray must not swallow a main-window notification.
                osd_window::restore_pending_json(&json);
            }
        }
    }
    #[cfg(feature = "ui-winui")]
    {
        let ui_h = UI_HWND.load(Ordering::SeqCst);
        if ui_h != 0 {
            unsafe {
                let _ = PostMessageW(HWND(ui_h as *mut _), WM_APP_SHOW_OSD, WPARAM(0), LPARAM(0));
            }
        }
    }
}

pub fn build_diagnostics() -> String {
    let s = collect_snapshot(true);
    let mut out = String::new();
    out.push_str(&format!(
        "MagicDeck {} (elevated={})\n",
        crate::maintenance::version::display_version(),
        s.app.elevated
    ));
    out.push_str(&format!(
        "Laptop: {} ({})\n",
        s.specs.laptop_name, s.specs.laptop_details
    ));
    out.push_str(&format!(
        "CPU: {}\nGPU: {}\n",
        s.specs.cpu_name, s.specs.gpu_name
    ));
    if let Some(ram) = s.specs.ram_gb {
        out.push_str(&format!("RAM: {} GB\n", ram));
    }
    out.push_str(&format!(
        "Power: plugged_in={} charging={} percent={:?} watts={:?}\n",
        s.power.plugged_in, s.power.charging, s.power.percent, s.battery_watts
    ));
    if let Some(bh) = s.battery_health {
        out.push_str(&format!(
            "Battery health: {}% ({}/{} mWh, cycles={:?})\n",
            bh.health_percent, bh.full_mwh, bh.designed_mwh, bh.cycles
        ));
    }
    out.push_str(&format!(
        "Charge: current={:?} chosen={:?} once={}\n",
        s.charge.current, s.charge.chosen, s.charge.once
    ));
    out.push_str(&format!(
        "Keyboard: current={:?} idle={}s\n",
        s.keyboard.current, s.keyboard.idle_seconds
    ));
    out.push_str(&format!(
        "Performance: honor={} windows={:?}\n",
        s.performance.honor_mode, s.performance.windows_mode
    ));
    out.push_str(&format!(
        "Sensors: cpu={:?}C gpu={:?}C fan1={:?} fan2={:?}\n",
        s.sensors.cpu_temp_c, s.sensors.gpu_temp_c, s.sensors.fan1_rpm, s.sensors.fan2_rpm
    ));
    let log_tail = crate::maintenance::logger::tail(40);
    if !log_tail.is_empty() {
        out.push_str("\n--- Recent log ---\n");
        out.push_str(&log_tail);
        out.push('\n');
    }
    out
}

fn open_or_focus_main_window(page: Option<&str>) {
    use std::sync::atomic::AtomicU64;
    use std::time::{SystemTime, UNIX_EPOCH};
    static LAST_OPEN_MS: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let prev = LAST_OPEN_MS.swap(now, Ordering::SeqCst);
    let running = win32::is_single_instance_running("Local\\MagicDeckUiSingleInstance");
    if page.is_none() && now.saturating_sub(prev) < if running { 250 } else { 700 } {
        return;
    }

    if let Err(err) = crate::runtime::launch::write_pending_page(page) {
        crate::maintenance::logger::warn(&err);
        return;
    }
    if running {
        crate::runtime::launch::signal_ui_show_from_tray();
        return;
    }
    // PendingPage carries the route as data; never splice registry strings
    // into an elevated command line. The cold host consumes it once.
    let _ = win32::spawn_self("--window");
}

fn sync_watchers() {
    touchpad::sync_event_listeners();
    crate::features::app_profiles::sync_watcher_if_changed();
    crate::features::popup_blocker::sync_watcher();
    hotkeys::sync_bios_key_listener();
}

fn stop_watchers() {
    if let Ok(mut slot) = TRAY_EVENTS.lock() {
        slot.take();
    }
    touchpad::stop_event_listeners();
    crate::features::app_profiles::shutdown_watcher(TRAY_RESTARTING.load(Ordering::SeqCst));
    crate::features::popup_blocker::stop_watcher();
    crate::features::game_tuning::cleanup_all();
    keep_awake::shutdown_host();
    crate::ui::game_hud::shutdown();
    hotkeys::stop_bios_key_listener(Some(std::time::Duration::from_millis(250)));
    crate::features::gpu_oc::unload_nvapi();
}

#[cfg(feature = "ui-winui")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrayShellReadiness {
    Ready { pending_show: bool },
    QuitRequested,
    FallbackClassic { pending_show: bool },
}

#[cfg(feature = "ui-winui")]
fn probe_notification_area_ready(hwnd: HWND) -> bool {
    use windows::Win32::UI::Shell::{NIF_STATE, NIS_HIDDEN};

    const PROBE_ICON_ID: u32 = 0x4D44_5052;
    if hwnd.0.is_null() {
        return false;
    }
    let Ok(tray_hwnd) = (unsafe { FindWindowW(w!("Shell_TrayWnd"), None) }) else {
        return false;
    };
    if tray_hwnd.0.is_null() {
        return false;
    }
    let nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: PROBE_ICON_ID,
        uFlags: NIF_MESSAGE | NIF_STATE,
        uCallbackMessage: WM_APP_TRAY,
        dwState: NIS_HIDDEN,
        dwStateMask: NIS_HIDDEN,
        ..Default::default()
    };
    let added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid).as_bool() };
    if !added {
        let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &nid) };
        return false;
    }
    let ver = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: PROBE_ICON_ID,
        Anonymous: NOTIFYICONDATAW_0 {
            uVersion: NOTIFYICON_VERSION_4,
        },
        ..Default::default()
    };
    let ver_ok = unsafe { Shell_NotifyIconW(NIM_SETVERSION, &ver).as_bool() };
    let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &nid) };
    ver_ok
}

/// Waits until Explorer's notification area accepts `Shell_NotifyIconW(NIM_ADD)` so
/// `windows-reactor`'s non-fallible `NotifyIcon` creation never panics during Windows logon.
#[cfg(feature = "ui-winui")]
fn wait_for_notification_area_ready() -> TrayShellReadiness {
    use std::cell::Cell;
    use std::time::{Duration, Instant};
    use windows::Win32::UI::WindowsAndMessaging::{PeekMessageW, PM_REMOVE};

    const WAIT_TIMER_ID: usize = 1;
    const POLL_INTERVAL_MS: u32 = 400;
    const ACTIVE_SESSION_TIMEOUT: Duration = Duration::from_secs(20);
    const MAX_LOCKED_WAIT: Duration = Duration::from_secs(600);

    thread_local! {
        static TB_MSG: Cell<u32> = const { Cell::new(0) };
        static WAIT_DONE: Cell<bool> = const { Cell::new(false) };
        static WAIT_QUIT: Cell<bool> = const { Cell::new(false) };
        static WAIT_SHOW: Cell<bool> = const { Cell::new(false) };
        static WAIT_ATTEMPTS: Cell<u32> = const { Cell::new(0) };
    }

    unsafe extern "system" fn boot_wait_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let tb = TB_MSG.with(Cell::get);
        if (tb != 0 && msg == tb) || (msg == WM_TIMER && wparam.0 == WAIT_TIMER_ID) {
            WAIT_ATTEMPTS.with(|c| c.set(c.get().saturating_add(1)));
            if probe_notification_area_ready(hwnd) {
                WAIT_DONE.with(|d| d.set(true));
            }
            return LRESULT(0);
        }
        match msg {
            WM_APP_QUIT => {
                WAIT_QUIT.with(|q| q.set(true));
                LRESULT(0)
            }
            WM_APP_SHOW_MAIN => {
                WAIT_SHOW.with(|s| s.set(true));
                if probe_notification_area_ready(hwnd) {
                    WAIT_DONE.with(|d| d.set(true));
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    WAIT_DONE.with(|d| d.set(false));
    WAIT_QUIT.with(|q| q.set(false));
    WAIT_SHOW.with(|s| s.set(false));
    WAIT_ATTEMPTS.with(|c| c.set(0));

    let cls = w!("MagicDeckTrayBootWait");
    let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
    let wc = WNDCLASSW {
        lpfnWndProc: Some(boot_wait_wnd_proc),
        hInstance: hinst.into(),
        lpszClassName: cls,
        ..Default::default()
    };
    unsafe {
        RegisterClassW(&wc);
    }
    let Ok(hwnd) = (unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            cls,
            w!("MagicDeckTrayBootWait"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            hinst,
            None,
        )
    }) else {
        return TrayShellReadiness::FallbackClassic {
            pending_show: false,
        };
    };
    if hwnd.0.is_null() {
        return TrayShellReadiness::FallbackClassic {
            pending_show: false,
        };
    }

    // Fast path: desktop shell is already up (normal interactive launch, < 2 ms).
    if probe_notification_area_ready(hwnd) {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        return TrayShellReadiness::Ready {
            pending_show: false,
        };
    }

    let tb_msg = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    TB_MSG.with(|m| m.set(tb_msg));
    if tb_msg != 0 {
        unsafe {
            let _ = ChangeWindowMessageFilterEx(hwnd, tb_msg, MSGFLT_ALLOW, None);
        }
    }

    crate::maintenance::logger::info(
        "Notification area not ready at startup; waiting for Windows taskbar",
    );

    let hwnd_raw = hwnd.0 as isize;
    let wait_events = win32::wait_for_named_events(vec![
        (
            "Local\\MagicDeckTrayQuit",
            Box::new(move || unsafe {
                let _ = PostMessageW(HWND(hwnd_raw as *mut _), WM_APP_QUIT, WPARAM(0), LPARAM(0));
            }),
        ),
        (
            "Local\\MagicDeckQuit",
            Box::new(move || unsafe {
                let _ = PostMessageW(HWND(hwnd_raw as *mut _), WM_APP_QUIT, WPARAM(0), LPARAM(0));
            }),
        ),
        (
            "Local\\MagicDeckShow",
            Box::new(move || unsafe {
                let _ = PostMessageW(
                    HWND(hwnd_raw as *mut _),
                    WM_APP_SHOW_MAIN,
                    WPARAM(0),
                    LPARAM(0),
                );
            }),
        ),
    ]);

    unsafe {
        let _ = SetTimer(hwnd, WAIT_TIMER_ID, POLL_INTERVAL_MS, None);
    }

    let started = Instant::now();
    let mut last_tick = started;
    let mut active_elapsed = Duration::ZERO;
    let mut outcome = TrayShellReadiness::FallbackClassic {
        pending_show: false,
    };

    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);

            if WAIT_QUIT.with(Cell::get) {
                outcome = TrayShellReadiness::QuitRequested;
                break;
            }
            if WAIT_DONE.with(Cell::get) {
                // Brief settle beat after racing Explorer startup, then re-verify once.
                std::thread::sleep(Duration::from_millis(250));
                let mut settle_msg = MSG::default();
                while PeekMessageW(&mut settle_msg, hwnd, 0, 0, PM_REMOVE).as_bool() {
                    if settle_msg.message == WM_APP_QUIT {
                        WAIT_QUIT.with(|q| q.set(true));
                    } else if settle_msg.message == WM_APP_SHOW_MAIN {
                        WAIT_SHOW.with(|s| s.set(true));
                    }
                }
                if WAIT_QUIT.with(Cell::get) {
                    outcome = TrayShellReadiness::QuitRequested;
                    break;
                }
                if probe_notification_area_ready(hwnd) {
                    let elapsed_ms = started.elapsed().as_millis();
                    let attempts = WAIT_ATTEMPTS.with(Cell::get);
                    crate::maintenance::logger::info(&format!(
                        "Notification area ready after {elapsed_ms} ms (attempts={attempts})"
                    ));
                    outcome = TrayShellReadiness::Ready {
                        pending_show: WAIT_SHOW.with(Cell::get),
                    };
                    break;
                }
                WAIT_DONE.with(|d| d.set(false));
            }

            let now = Instant::now();
            let delta = now.saturating_duration_since(last_tick);
            last_tick = now;
            if win32::is_active_console_session() {
                active_elapsed += delta;
            }
            if active_elapsed >= ACTIVE_SESSION_TIMEOUT || started.elapsed() >= MAX_LOCKED_WAIT {
                crate::maintenance::logger::warn(&format!(
                    "Notification area still unavailable after {} ms (active={} ms); falling back to classic tray",
                    started.elapsed().as_millis(),
                    active_elapsed.as_millis()
                ));
                outcome = TrayShellReadiness::FallbackClassic {
                    pending_show: WAIT_SHOW.with(Cell::get),
                };
                break;
            }
        }
        let _ = KillTimer(hwnd, WAIT_TIMER_ID);
        drop(wait_events);
        let mut drain = MSG::default();
        while PeekMessageW(&mut drain, hwnd, 0, 0, PM_REMOVE).as_bool() {
            if drain.message == WM_APP_QUIT {
                outcome = TrayShellReadiness::QuitRequested;
            } else if drain.message == WM_APP_SHOW_MAIN {
                outcome = match outcome {
                    TrayShellReadiness::Ready { .. } => {
                        TrayShellReadiness::Ready { pending_show: true }
                    }
                    TrayShellReadiness::FallbackClassic { .. } => {
                        TrayShellReadiness::FallbackClassic { pending_show: true }
                    }
                    TrayShellReadiness::QuitRequested => TrayShellReadiness::QuitRequested,
                };
            }
        }
        let _ = DestroyWindow(hwnd);
    }

    outcome
}

#[cfg(feature = "ui-winui")]
fn point_near_rect(
    pt: windows::Win32::Foundation::POINT,
    rc: windows::Win32::Foundation::RECT,
    margin: i32,
) -> bool {
    pt.x >= rc.left.saturating_sub(margin)
        && pt.x <= rc.right.saturating_add(margin)
        && pt.y >= rc.top.saturating_sub(margin)
        && pt.y <= rc.bottom.saturating_add(margin)
}

#[cfg(feature = "ui-winui")]
fn is_cursor_near_taskbar() -> bool {
    use windows::Win32::Foundation::{POINT, RECT};
    use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetWindowRect};

    const MARGIN_PX: i32 = 48;
    let mut pt = POINT::default();
    if unsafe { GetCursorPos(&mut pt) }.is_err() {
        return false;
    }
    for cls in [w!("Shell_TrayWnd"), w!("Shell_SecondaryTrayWnd")] {
        if let Ok(hwnd) = unsafe { FindWindowW(cls, None) } {
            if !hwnd.0.is_null() {
                let mut rc = RECT::default();
                if unsafe { GetWindowRect(hwnd, &mut rc) }.is_ok()
                    && point_near_rect(pt, rc, MARGIN_PX)
                {
                    return true;
                }
            }
        }
    }
    false
}

fn run_tray_daemon(restart: Option<win32::TrayRestartAttempt>) {
    let icon_path = ensure_tray_icon_file();
    #[cfg(not(feature = "ui-winui"))]
    let _ = restart;
    #[cfg(feature = "ui-winui")]
    if restart != Some(win32::TrayRestartAttempt::Recover)
        && crate::state::read_tray_menu_style() != "standard"
    {
        match wait_for_notification_area_ready() {
            TrayShellReadiness::QuitRequested => {
                if restart.is_some() {
                    // An explicit quit during startup cancels supervisor recovery.
                    std::process::exit(0);
                }
                return;
            }
            TrayShellReadiness::Ready { pending_show } => {
                if pending_show {
                    PENDING_BOOT_SHOW.store(true, Ordering::SeqCst);
                }
                match App::run_application::<TrayOnlyApp>(icon_path.clone()) {
                    Ok(()) => return,
                    Err(e) => {
                        REACTOR_TRAY_ACTIVE.store(false, Ordering::SeqCst);
                        win32::set_preserve_working_set(false);
                        let old = MSG_HWND.load(Ordering::SeqCst);
                        if old != 0 {
                            cleanup_tray_host(HWND(old as *mut _));
                        }
                        if restart.is_some() {
                            crate::maintenance::logger::error(&format!(
                                "Reactor tray startup failed: {e}"
                            ));
                            return;
                        }
                        crate::maintenance::logger::error(&format!(
                            "Reactor tray error: {e}; falling back to classic tray"
                        ));
                    }
                }
            }
            TrayShellReadiness::FallbackClassic { pending_show } => {
                if restart.is_some() {
                    return;
                }
                if pending_show {
                    PENDING_BOOT_SHOW.store(true, Ordering::SeqCst);
                }
            }
        }
    }
    win32::opt_out_thread_efficiency_mode(false);
    init_tray_window(&icon_path, true);
    #[cfg(feature = "ui-winui")]
    if PENDING_BOOT_SHOW.swap(false, Ordering::SeqCst) {
        open_or_focus_main_window(None);
    }
    std::thread::spawn(|| {
        if !win32::is_elevated() {
            touchpad::reapply();
        }
        touchpad::sync_event_listeners();
        tray_menu::refresh_entries();
        spawn_tooltip_refresh_throttled(true);
    });
    win32::set_efficiency_mode(true);

    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn load_small_tray_icon(path: &Path) -> HICON {
    let wide: Vec<u16> = path
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain(Some(0))
        .collect();
    unsafe {
        let h = LoadImageW(
            None,
            PCWSTR(wide.as_ptr()),
            IMAGE_ICON,
            GetSystemMetrics(SM_CXSMICON),
            GetSystemMetrics(SM_CYSMICON),
            LR_LOADFROMFILE,
        );
        match h {
            Ok(handle) => HICON(handle.0),
            Err(_) => HICON::default(),
        }
    }
}

fn copy_tooltip_wide(tip: &str) -> [u16; 128] {
    let mut buf = [0u16; 128];
    let mut i = 0usize;
    for ch in tip.chars() {
        if ch == '\0' || i + ch.len_utf16() > 127 {
            break;
        }
        let mut encoded = [0u16; 2];
        for &unit in ch.encode_utf16(&mut encoded).iter() {
            buf[i] = unit;
            i += 1;
        }
    }
    buf
}

fn build_nid(hwnd: HWND, hicon: HICON, tip: Option<&str>) -> NOTIFYICONDATAW {
    let mut flags = NIF_MESSAGE | NIF_ICON;
    let tip_arr = if let Some(t) = tip {
        flags |= NIF_TIP | NIF_SHOWTIP;
        copy_tooltip_wide(t)
    } else {
        [0u16; 128]
    };
    NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        uFlags: flags,
        uCallbackMessage: WM_APP_TRAY,
        hIcon: hicon,
        szTip: tip_arr,
        ..Default::default()
    }
}

fn add_tray_icon(hwnd: HWND) -> bool {
    let icon_raw = TRAY_ICON_HANDLE.load(Ordering::SeqCst);
    let hicon = HICON(icon_raw as *mut _);
    let tip = LAST_TOOLTIP_TEXT
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .or_else(|| Some("MagicDeck".to_string()));
    let nid = build_nid(hwnd, hicon, tip.as_deref());
    unsafe {
        // Let the message loop handle Fn keys and OSD even before Explorer is ready.
        if !Shell_NotifyIconW(NIM_ADD, &nid).as_bool()
            && !Shell_NotifyIconW(NIM_MODIFY, &nid).as_bool()
        {
            if SetTimer(hwnd, TIMER_TRAY_RETRY, 1000, None) == 0 && tray_restart_needs_ready() {
                crate::maintenance::logger::error("Failed to schedule replacement tray icon retry");
                PostQuitMessage(1);
            }
            return false;
        }
        let _ = KillTimer(hwnd, TIMER_TRAY_RETRY);
        let ver = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_ICON_ID,
            Anonymous: NOTIFYICONDATAW_0 {
                uVersion: NOTIFYICON_VERSION_4,
            },
            ..Default::default()
        };
        let _ = Shell_NotifyIconW(NIM_SETVERSION, &ver);
    }
    true
}

fn update_tray_tooltip(hwnd: HWND, tip: &str) {
    if let Ok(mut g) = LAST_TOOLTIP_TEXT.lock() {
        if g.as_deref() == Some(tip) {
            return;
        }
        *g = Some(tip.to_string());
    }
    let icon_raw = TRAY_ICON_HANDLE.load(Ordering::SeqCst);
    let hicon = HICON(icon_raw as *mut _);
    let nid = build_nid(hwnd, hicon, Some(tip));
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

fn remove_tray_icon(hwnd: HWND) {
    let nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        ..Default::default()
    };
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

pub fn tray_middle_trim_enabled() -> bool {
    registry::read_hkcu_flag(registry::H_SUPER_KEY, TRAY_MIDDLE_TRIM_KEY).unwrap_or(false)
}

pub fn set_tray_middle_trim_enabled(enabled: bool) -> Result<(), String> {
    registry::write_hkcu_flag(registry::H_SUPER_KEY, TRAY_MIDDLE_TRIM_KEY, Some(enabled))
}

struct TrayTrimGuard<'a>(&'a AtomicBool);

impl<'a> TrayTrimGuard<'a> {
    fn acquire(busy: &'a AtomicBool) -> Option<Self> {
        busy.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| Self(busy))
    }
}

impl Drop for TrayTrimGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn start_tray_memory_trim() {
    let Some(guard) = TrayTrimGuard::acquire(&TRAY_TRIM_BUSY) else {
        return;
    };
    if let Err(error) = std::thread::Builder::new().spawn(move || {
        let _guard = guard;
        let tier = memory_trim::saved_tier();
        let report = memory_trim::optimize_memory(tier, win32::is_elevated());
        memory_trim::post_trim_osd(&report);
        notify_refresh();
    }) {
        crate::maintenance::logger::info(&format!("Failed to start tray memory trim: {error}"));
    }
}

fn middle_click_should_trim(event: u32, enabled: bool) -> bool {
    enabled && event == WM_MBUTTONUP
}

fn enqueue_tray_charge(
    title: &'static str,
    job: impl FnOnce() -> Result<(), String> + Send + 'static,
) {
    if !charge_limit::enqueue_charge(move || {
        if let Err(err) = job() {
            osd_window::post_popup(osd_window::PopupIcon::Warning, title, Some(err), None);
        }
        notify_refresh();
    }) {
        osd_window::post_popup(
            osd_window::PopupIcon::Warning,
            title,
            Some(t(
                "Could not start the charge settings task. Please try again.",
            )),
            None,
        );
    }
}

fn handle_tray_cmd(cmd: &str, hwnd: HWND) {
    let eq = |s: &str| cmd == s;
    if eq("admin") {
        restart_elevated_tray(hwnd);
    } else if eq("ram_trim") {
        start_tray_memory_trim();
    } else if eq("settings") {
        open_or_focus_main_window(None);
    } else if eq("cleaner") {
        open_or_focus_main_window(Some("cleaner"));
    } else if eq("popup_open") {
        open_or_focus_main_window(Some("popup_blocker"));
    } else if eq("popup_pick") {
        let _ = registry::write_hkcu_flag(
            registry::H_SUPER_KEY,
            "PopupBlocker.PendingPick",
            Some(true),
        );
        open_or_focus_main_window(Some("popup_blocker"));
    } else if eq("popup_toggle") {
        if crate::features::popup_blocker::toggle_master_enabled().is_ok() {
            crate::features::popup_blocker::sync_watcher();
            tray_menu::mark_dirty();
            post_menu_sync(hwnd);
        }
        return;
    } else if eq("popup_pause") {
        if crate::features::popup_blocker::toggle_pause_one_hour().is_ok() {
            crate::features::popup_blocker::sync_watcher();
            tray_menu::mark_dirty();
            post_menu_sync(hwnd);
        }
        return;
    } else if eq("hotkeys_page") {
        open_or_focus_main_window(Some("input"));
    } else if eq("drivers") {
        open_or_focus_main_window(Some("drivers"));
    } else if eq("ka_off") {
        keep_awake::stop();
    } else if eq("ka_30") {
        let _ = keep_awake::start(Some(30));
    } else if eq("ka_60") {
        let _ = keep_awake::start(Some(60));
    } else if eq("ka_120") {
        let _ = keep_awake::start(Some(120));
    } else if eq("ka_240") {
        let _ = keep_awake::start(Some(240));
    } else if eq("ka_indef") {
        let _ = keep_awake::start(None);
    } else if eq("ka_remote") {
        if keep_awake::snapshot().remote_mode {
            keep_awake::stop();
        } else {
            let _ = keep_awake::start_remote_mode();
        }
    } else if let Some(preset) = match cmd {
        "chg_home" => Some("Home"),
        "chg_office" => Some("Office"),
        "chg_travel" => Some("Travel"),
        "chg_off" => Some("Off"),
        _ => None,
    } {
        enqueue_tray_charge("充电保护切换失败", move || {
            charge_limit::select_preset(preset)
        });
        return;
    } else if eq("chg_custom") || cmd.starts_with("chg_custom:") {
        let target_id = cmd
            .strip_prefix("chg_custom:")
            .map(str::to_string)
            .unwrap_or_else(|| charge_limit::CUSTOM_PROFILE_ID.to_string());
        enqueue_tray_charge("自定义充电方案切换失败", move || {
            let profile = charge_limit::find_custom_profile(&target_id)
                .or_else(charge_limit::read_custom_profile)
                .ok_or_else(|| "未找到自定义充电方案".to_string())?;
            charge_limit::apply_custom_profile(&profile)
        });
        return;
    } else if eq("chg_once") {
        enqueue_tray_charge("单次满充切换失败", charge_limit::toggle_charge_once);
        return;
    } else if eq("kb_off") || eq("kb_dim") || eq("kb_bright") || eq("kb_auto") {
        let mode = match cmd {
            "kb_off" => "Off",
            "kb_dim" => "Dim",
            "kb_bright" => "Bright",
            _ => "Auto",
        };
        win32::spawn_bg("md-tray-kb", move || {
            let _ = privileged::run_action("keyboard-light", mode, true);
            notify_refresh();
        });
        return;
    } else if let Some(secs) = cmd.strip_prefix("kb_idle_") {
        let secs = secs.to_string();
        win32::spawn_bg("md-tray-kb", move || {
            let _ = privileged::run_action("keyboard-light-timeout", &secs, true);
            notify_refresh();
        });
        return;
    } else if eq("fn_std") || eq("fn_media") {
        let mode = if eq("fn_std") { "Standard" } else { "Media" };
        win32::spawn_bg("md-tray-fn", move || {
            let _ = privileged::run_action("fn-mode", mode, true);
            notify_refresh();
        });
        return;
    } else if eq("snd_spatial") || eq("snd_stereo") {
        let val = if eq("snd_spatial") { "true" } else { "false" };
        win32::spawn_bg("md-tray-snd", move || {
            let _ = privileged::run_action("spatial-audio", val, true);
            notify_refresh();
        });
        return;
    } else if let Some(hz_str) = cmd.strip_prefix("disp_hz_") {
        if let Ok(hz) = hz_str.parse::<u32>() {
            win32::spawn_bg("md-tray-disp", move || {
                let _ = display::set_auto_rate(false);
                let _ = display::set_refresh_rate(hz);
                notify_refresh();
            });
        }
        return;
    } else if eq("disp_auto") {
        win32::spawn_bg("md-tray-disp", || {
            let _ = display::set_auto_rate(true);
            notify_refresh();
        });
        return;
    } else if eq("disp_curtain") {
        display::toggle_black_curtain();
    } else if eq("disp_ext") {
        win32::spawn_bg("md-tray-disp", || {
            let next = !display::is_external_only_active();
            let _ = display::set_external_only(next);
            notify_refresh();
        });
        return;
    } else if eq("shadow_off") || eq("shadow_soft") || eq("shadow_strong") {
        let mode = match cmd {
            "shadow_soft" => "soft",
            "shadow_strong" => "strong",
            _ => "off",
        };
        win32::spawn_bg("md-tray-shadow", move || {
            let _ = display::set_shadow_boost(mode);
            notify_refresh();
        });
        return;
    } else if eq("turbo_full") || eq("turbo_gaming") || eq("turbo_eff") || eq("turbo_off") {
        let mode = match cmd {
            "turbo_full" => "full",
            "turbo_gaming" => "gaming",
            "turbo_eff" => "efficient",
            _ => "off",
        };
        win32::spawn_bg("md-tray-turbo", move || {
            let _ = crate::features::power_tuning::set_turbo_mode(mode);
            notify_refresh();
        });
        return;
    } else if eq("col_native") || eq("col_srgb") || eq("col_p3") || eq("col_adobe") {
        let mode = match cmd {
            "col_srgb" => "sRGB",
            "col_p3" => "DisplayP3",
            "col_adobe" => "AdobeRGB",
            _ => "Native",
        };
        win32::spawn_bg("md-tray-col", move || {
            let _ = display::set_color_mode(mode);
            notify_refresh();
        });
        return;
    } else if eq("col_white") {
        win32::spawn_bg("md-tray-col", || {
            let cur = registry::read_hkcu_flag(registry::H_SUPER_KEY, "Color.NativeWhite")
                .unwrap_or(false);
            let _ = display::set_native_white(!cur);
            notify_refresh();
        });
        return;
    } else if eq("perf_smart") || eq("perf_perf") || eq("perf_hunter") {
        let mode = match cmd {
            "perf_perf" => "Performance",
            "perf_hunter" => "Hunter",
            _ => "Smart",
        };
        win32::spawn_bg("md-tray-perf", move || {
            match privileged::run_action("performance-mode", mode, true) {
                Ok(()) => hotkeys::show_perf_osd(mode),
                Err(e) => osd_window::post_popup_sized(
                    osd_window::PopupIcon::PowerFail,
                    t("Power mode"),
                    Some(t(&e)),
                    None,
                    Some(300.0),
                ),
            }
            notify_refresh();
        });
        return;
    } else if let Some(g_str) = cmd.strip_prefix("perf_gear_") {
        if let Ok(g) = g_str.parse::<u8>() {
            win32::spawn_bg("md-tray-perf", move || {
                match privileged::run_action("hunter-gear", &g.to_string(), true) {
                    Ok(()) => hotkeys::show_perf_osd("Hunter"),
                    Err(e) => osd_window::post_popup_sized(
                        osd_window::PopupIcon::PowerFail,
                        t("Power mode"),
                        Some(t(&e)),
                        None,
                        Some(300.0),
                    ),
                }
                notify_refresh();
            });
        }
        return;
    } else if eq("win_eff") || eq("win_bal") || eq("win_perf") {
        let mode = match cmd {
            "win_eff" => "Efficiency",
            "win_perf" => "Performance",
            _ => "Balanced",
        };
        win32::spawn_bg("md-tray-winpwr", move || {
            let _ = crate::features::power_tuning::set_power_overlay_mode_guarded(mode);
            notify_refresh();
        });
        return;
    } else if let Some(gpu_mode) = match cmd {
        "gpu_hybrid" => Some("Hybrid"),
        "gpu_smart" => Some("Smart"),
        "gpu_integrated" => Some("Integrated"),
        "gpu_discrete" => Some("Discrete"),
        _ => None,
    } {
        win32::spawn_bg("md-tray-gpu", move || {
            match privileged::run_action_detailed("gpu-mode", gpu_mode, true) {
                Ok(privileged::PrivilegedOutcome::AppliedNeedsReboot) => {
                    osd_window::post_popup(
                        osd_window::PopupIcon::Info,
                        t("Graphics"),
                        Some(t("Restart your laptop to apply the graphics mode.")),
                        None,
                    );
                }
                Ok(privileged::PrivilegedOutcome::Unconfirmed) => {
                    osd_window::post_popup(
                        osd_window::PopupIcon::Warning,
                        t("Graphics"),
                        Some("提权结果未确认，请刷新核对当前显卡模式".into()),
                        None,
                    );
                }
                Ok(privileged::PrivilegedOutcome::Applied) => {}
                Err(e) => {
                    osd_window::post_popup(
                        osd_window::PopupIcon::Warning,
                        t("Graphics"),
                        Some(e),
                        None,
                    );
                }
            }
            notify_refresh();
        });
        return;
    } else if eq("fan_turbo") {
        let next = !crate::features::cooling::read_state().fan_full;
        win32::spawn_bg("md-tray-fan", move || {
            let res = privileged::run_action("fan-full", if next { "true" } else { "false" }, true);
            if res.is_ok() {
                osd_window::post_popup(
                    osd_window::PopupIcon::Info,
                    t(if next {
                        "Turbo fan on"
                    } else {
                        "Turbo fan off"
                    }),
                    None,
                    None,
                );
            }
            notify_refresh();
        });
        return;
    } else if eq("touch_toggle") {
        win32::spawn_bg("md-tray-touch", || {
            let off = devices::is_touchscreen_disabled().unwrap_or(false);
            let _ = privileged::run_action(
                "touchscreen-off",
                if !off { "true" } else { "false" },
                true,
            );
            notify_refresh();
        });
        return;
    } else if eq("tp_soft") || eq("tp_med") || eq("tp_strong") {
        let level = match cmd {
            "tp_soft" => "Soft",
            "tp_strong" => "Strong",
            _ => "Medium",
        };
        win32::spawn_bg("md-tray-tp", move || {
            let _ = touchpad::set_vibration(level);
            notify_refresh();
        });
        return;
    } else if eq("startup") {
        win32::spawn_bg("md-tray-startup", || {
            let next = !autostart::is_enabled();
            if let Err(err) =
                privileged::run_action("startup-enabled", if next { "true" } else { "false" }, true)
            {
                osd_window::post_popup(
                    osd_window::PopupIcon::Warning,
                    "开机自启设置失败",
                    Some(err),
                    None,
                );
            }
            notify_refresh();
        });
        return;
    } else if eq("exit") {
        let _ = win32::signal_show_event("Local\\MagicDeckUiQuit");
        fast_exit_tray(hwnd);
        return;
    }
    notify_refresh();
}

const ICON_BYTES: &[u8] = include_bytes!("../assets/icon.ico");

fn ensure_icon_bytes_at(path: &Path) -> bool {
    if std::fs::read(path).ok().as_deref() == Some(ICON_BYTES) {
        return true;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(path, ICON_BYTES).is_ok()
}

fn ensure_tray_icon_file() -> PathBuf {
    let primary = std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir())
        .join("MagicDeck")
        .join("magicdeck.ico");
    if ensure_icon_bytes_at(&primary) {
        return primary;
    }
    let fallback = std::env::temp_dir().join("MagicDeck").join("magicdeck.ico");
    let _ = ensure_icon_bytes_at(&fallback);
    fallback
}

fn extract_largest_png_from_ico(ico: &[u8]) -> Option<&[u8]> {
    if ico.len() < 6 {
        return None;
    }
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    let mut best: Option<(u32, &[u8])> = None;
    for i in 0..count {
        let entry_off = 6 + i * 16;
        if entry_off + 16 > ico.len() {
            break;
        }
        let w = if ico[entry_off] == 0 {
            256
        } else {
            ico[entry_off] as u32
        };
        let size = u32::from_le_bytes(ico[entry_off + 8..entry_off + 12].try_into().ok()?) as usize;
        let offset =
            u32::from_le_bytes(ico[entry_off + 12..entry_off + 16].try_into().ok()?) as usize;
        if offset + size <= ico.len() && size >= 8 && &ico[offset..offset + 4] == b"\x89PNG" {
            if best.is_none_or(|(bw, _)| w > bw) {
                best = Some((w, &ico[offset..offset + size]));
            }
        }
    }
    best.map(|(_, bytes)| bytes)
}

fn ensure_app_logo_file(fallback_ico: &PathBuf) -> PathBuf {
    let Some(png) = extract_largest_png_from_ico(ICON_BYTES) else {
        return fallback_ico.clone();
    };
    let dir = std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir())
        .join("MagicDeck");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("magicdeck-logo.png");
    let needs_write = std::fs::metadata(&path)
        .map(|m| m.len() != png.len() as u64)
        .unwrap_or(true);
    if needs_write {
        let _ = std::fs::write(&path, png);
    }
    path
}

#[derive(Default)]
pub(crate) struct RefreshQueue {
    running: bool,
    pending: bool,
}

impl RefreshQueue {
    pub(crate) fn request(&mut self, force: bool) -> bool {
        if self.running {
            self.pending |= force;
            return false;
        }
        self.running = true;
        true
    }

    pub(crate) fn finish(&mut self) -> bool {
        self.running = std::mem::take(&mut self.pending);
        self.running
    }
}

#[derive(Default)]
struct BgWork {
    schedule_due: bool,
    menu_due: bool,
    tooltip_queue: RefreshQueue,
}

fn bg_worker() -> &'static Arc<(Mutex<BgWork>, Condvar)> {
    static BG: OnceLock<Arc<(Mutex<BgWork>, Condvar)>> = OnceLock::new();
    BG.get_or_init(|| {
        let pair = Arc::new((Mutex::new(BgWork::default()), Condvar::new()));
        let worker_pair = Arc::clone(&pair);
        let _ = std::thread::Builder::new()
            .name("md-bg-worker".into())
            .spawn(move || loop {
                let (run_tooltip, run_menu, run_schedule) = {
                    let (lock, cv) = &*worker_pair;
                    let mut guard = match lock.lock() {
                        Ok(g) => g,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    while !guard.tooltip_queue.running
                        && !guard.menu_due
                        && !guard.schedule_due
                    {
                        guard = match cv.wait(guard) {
                            Ok(g) => g,
                            Err(poisoned) => poisoned.into_inner(),
                        };
                    }
                    let rt = guard.tooltip_queue.running;
                    let rm = std::mem::take(&mut guard.menu_due);
                    let rs = std::mem::take(&mut guard.schedule_due);
                    (rt, rm, rs)
                };

                if run_menu {
                    if tray_menu::is_dirty() {
                        tray_menu::refresh_entries();
                    }
                    #[cfg(feature = "ui-winui")]
                    {
                        let h = MSG_HWND.load(Ordering::SeqCst);
                        if h != 0 && REACTOR_TRAY_ACTIVE.load(Ordering::Relaxed) {
                            unsafe {
                                let _ = PostMessageW(
                                    HWND(h as *mut _),
                                    WM_APP_MENU_SYNC,
                                    WPARAM(0),
                                    LPARAM(0),
                                );
                            }
                        }
                    }
                }

                if run_tooltip {
                    loop {
                        // Reuse lightweight tooltip telemetry; skip battery/charger EC reads and control states.
                        let sample = crate::hardware::sensors::read_tray_tooltip();
                        let tip = crate::ui::tray_tooltip::Rows::format_native_tooltip(&sample);
                        let h = MSG_HWND.load(Ordering::SeqCst);
                        if h != 0 {
                            if let Ok(mut slot) = PENDING_TOOLTIP.lock() {
                                *slot = Some(tip);
                            }
                            unsafe {
                                let _ = PostMessageW(
                                    HWND(h as *mut _),
                                    WM_APP_TOOLTIP,
                                    WPARAM(0),
                                    LPARAM(0),
                                );
                            }
                        }
                        if tray_menu::is_dirty() {
                            tray_menu::refresh_entries();
                            #[cfg(feature = "ui-winui")]
                            if h != 0 && REACTOR_TRAY_ACTIVE.load(Ordering::Relaxed) {
                                unsafe {
                                    let _ = PostMessageW(
                                        HWND(h as *mut _),
                                        WM_APP_MENU_SYNC,
                                        WPARAM(0),
                                        LPARAM(0),
                                    );
                                }
                            }
                        }
                        let again = match worker_pair.0.lock() {
                            Ok(mut g) => g.tooltip_queue.finish(),
                            Err(poisoned) => poisoned.into_inner().tooltip_queue.finish(),
                        };
                        if !again {
                            break;
                        }
                    }
                }

                if run_schedule {
                    if win32::is_active_console_session() && schedule::tick() {
                        notify_refresh();
                    }
                }
            });
        pair
    })
}

fn request_menu_refresh_async() {
    let pair = bg_worker();
    match pair.0.lock() {
        Ok(mut g) => g.menu_due = true,
        Err(poisoned) => poisoned.into_inner().menu_due = true,
    }
    pair.1.notify_one();
}

fn spawn_tooltip_refresh_throttled(force: bool) {
    if let Ok(mut last) = LAST_TIP_POLL.lock() {
        if !force {
            let min_gap_ms = if tray_menu::is_dirty() { 300 } else { 1500 };
            if last.is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(min_gap_ms)) {
                return;
            }
        }
        *last = Some(std::time::Instant::now());
    } else if !force {
        return;
    }
    let pair = bg_worker();
    let should_notify = match pair.0.lock() {
        Ok(mut g) => g.tooltip_queue.request(force),
        Err(poisoned) => poisoned.into_inner().tooltip_queue.request(force),
    };
    if should_notify {
        pair.1.notify_one();
    }
}

fn restart_elevated_tray(hwnd: HWND) {
    if win32::spawn_elevated_self("--tray") {
        fast_exit_tray(hwnd);
    } else {
        osd_window::show_with_icon(
            "\u{E7BA}",
            &t("Still in limited mode"),
            Some(&t("The app with admin rights didn't start")),
        );
    }
}

fn signal_external_refresh() {
    let _ = win32::signal_show_event("Local\\MagicDeckRefresh");
    let _ = win32::signal_show_event("Local\\MagicDeckUiRefresh");
}

// OEM processes can start before Explorer or several seconds after logon.
// Keep the checks independent of the power calibration and never re-arm full mode.
fn reconcile_startup_osd(hardware_ready: std::sync::mpsc::Receiver<()>, recovering_game: bool) {
    use crate::features::pc_manager_compat::{oem_status, read_mode};
    let mut attempts = 0;
    for delay in [0, 3, 8, 15] {
        std::thread::sleep(std::time::Duration::from_secs(delay));
        let mode = read_mode();
        if mode != "full" {
            return;
        }
        let before = oem_status();
        if !before.needs_startup_takeover(&mode, attempts > 0) {
            continue;
        }
        attempts += 1;
        let result = installer::apply_oem_takeover(true);
        if let Err(reason) = result {
            crate::maintenance::logger::warn(&format!("Startup OEM check {attempts}: {reason}"));
        } else {
            crate::maintenance::logger::info("Startup OEM takeover verified");
        }
        signal_external_refresh();
        // Re-apply AC preferences only after the normal boot writes have finished.
        // The sender is dropped once, so subsequent checks never block.
        let _ = hardware_ready.recv();
        if read_mode() != "full" {
            return;
        }
        if !recovering_game {
            if let Some(_guard) = crate::features::app_profiles::automatic_settings_guard() {
                if (before.osd_running || before.controller_running)
                    && win32::get_power_state().plugged_in
                {
                    let _ =
                        crate::features::performance_mode::restore_ac_preference_on_boot_or_resume(
                        );
                }
            }
        }
        if attempts == 2 {
            break;
        }
    }
}

/// Short-lived elevated startup helper (`MagicDeck.exe --apply-startup`).
/// Batches all one-shot hardware/OEM writes into a transient process so WMI/COM/NVAPI/BIOS
/// allocations are returned 100% to Windows instead of staying resident in `--tray`.
pub fn run_apply_startup_cli() -> i32 {
    if !win32::is_elevated() {
        crate::maintenance::logger::warn("--apply-startup denied: process is not elevated");
        return 1;
    }
    win32::opt_out_thread_efficiency_mode(true);
    let initial_plugged = win32::get_power_state().plugged_in;
    crate::maintenance::logger::info(&format!(
        "Startup helper started (plugged_in={initial_plugged})"
    ));

    let recovering_game = std::env::var_os("MAGICDECK_RECOVERING_GAME").is_some();
    let (hardware_ready, ready) = std::sync::mpsc::channel();
    let oem_thread = (crate::features::pc_manager_compat::read_mode() == "full")
        .then(|| std::thread::spawn(move || reconcile_startup_osd(ready, recovering_game)));

    let automatic = || {
        (!recovering_game)
            .then(crate::features::app_profiles::automatic_settings_guard)
            .flatten()
    };
    if !initial_plugged {
        // DC cold boot: align dGPU/refresh before slow WMI, strictly decoupled from AC.
        if let Some(_guard) = automatic() {
            let _ = crate::features::gpu_mux::sync_for_power_source_sync(false);
            let _ = crate::features::power_tuning::apply_refresh_for_power_source(false);
            crate::features::power_tuning::handle_power_source_change(false);
            if let Err(err) = charge_limit::restore_on_startup(false) {
                crate::maintenance::logger::warn(&format!("Charge-once startup reconcile: {err}"));
            }
            let _ = crate::features::performance_mode::sync_from_bios();
        } else if let Err(err) = charge_limit::restore_on_startup(false) {
            crate::maintenance::logger::warn(&format!("Charge-once startup reconcile: {err}"));
        }
    } else if let Some(_guard) = automatic() {
        // AC cold boot: strictly decoupled from DC tuning.
        let _ = crate::features::gpu_mux::sync_for_power_source_sync(true);
        let _ = crate::features::power_tuning::apply_refresh_for_power_source(true);
        crate::features::power_tuning::handle_power_source_change(true);
        if let Err(err) = charge_limit::restore_on_startup(true) {
            crate::maintenance::logger::warn(&format!("Charge-once startup reconcile: {err}"));
        }
        let _ = crate::features::performance_mode::restore_ac_preference_on_boot_or_resume();
    } else if let Err(err) = charge_limit::restore_on_startup(true) {
        crate::maintenance::logger::warn(&format!("Charge-once startup reconcile: {err}"));
    }

    crate::features::cooling::apply_startup();
    if let Some(_guard) = automatic() {
        crate::features::gpu_oc::apply_startup();
    }
    crate::features::keyboard_light::probe_auto_supported_once();
    if crate::features::keyboard_light::is_theme_enabled() {
        let _ = crate::features::keyboard_light::reconcile_theme(true);
    } else if schedule::is_enabled() {
        let _ = schedule::tick();
    }
    let _ = crate::features::devices::sync_touchpad_with_mouse(false);
    touchpad::reapply();
    crate::maintenance::autostart::migrate_legacy_if_needed();
    drop(hardware_ready);
    signal_external_refresh();

    if let Some(t) = oem_thread {
        let _ = t.join();
    }
    crate::features::gpu_oc::unload_nvapi();
    crate::maintenance::logger::info("Startup helper finished");
    0
}

fn spawn_apply_startup_helper(recovering_game: bool) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let Ok(exe) = std::env::current_exe() else {
        crate::maintenance::logger::warn("Failed to locate current exe for --apply-startup");
        return;
    };
    let mut command = std::process::Command::new(exe);
    if recovering_game {
        command.env("MAGICDECK_RECOVERING_GAME", "1");
    }
    let child = command
        .arg("--apply-startup")
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
    let child = match child {
        Ok(c) => c,
        Err(e) => {
            crate::maintenance::logger::warn(&format!("Failed to spawn --apply-startup: {e}"));
            return;
        }
    };
    crate::maintenance::logger::info(&format!(
        "Spawned --apply-startup helper (pid={})",
        child.id()
    ));
    let child_slot = std::sync::Arc::new(std::sync::Mutex::new(Some(child)));
    let thread_slot = std::sync::Arc::clone(&child_slot);
    if let Err(e) = std::thread::Builder::new()
        .name("md-startup-wait".into())
        .spawn(move || {
            if let Some(child) = thread_slot
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                wait_for_apply_startup_helper(child);
            }
        })
    {
        crate::maintenance::logger::warn(&format!(
            "Failed to spawn md-startup-wait thread: {e}; waiting inline"
        ));
        if let Some(child) = child_slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            wait_for_apply_startup_helper(child);
        }
    }
}

fn wait_for_apply_startup_helper(mut child: std::process::Child) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                crate::maintenance::logger::info(&format!(
                    "--apply-startup exited with status={status}"
                ));
                break;
            }
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            Ok(None) => {
                crate::maintenance::logger::warn(
                    "--apply-startup timed out after 60s; terminating helper",
                );
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
            Err(e) => {
                crate::maintenance::logger::warn(&format!("--apply-startup wait error: {e}"));
                break;
            }
        }
    }
    sync_watchers();
    notify_refresh();
    win32::trim_idle_memory();
}

fn apply_early_boot_hardware_defaults() {
    let recovering_game = crate::features::app_profiles::protect_game_settings();
    crate::features::app_profiles::reconcile_recovery_journal_on_startup();
    let seen = registry::read_hkcu_flag(registry::H_SUPER_KEY, "App.FirstRunDone").unwrap_or(false);
    if !seen {
        let _ = registry::write_hkcu_flag(registry::H_SUPER_KEY, "App.FirstRunDone", Some(true));
        if let Err(err) = charge_limit::init_default_preset() {
            crate::maintenance::logger::warn(&format!("Initial charge preset: {err}"));
        }
    }
    init_power_source();
    if win32::is_elevated() {
        spawn_apply_startup_helper(recovering_game);
    }
}

fn init_tray_restart_state() {
    init_power_source();
    crate::maintenance::logger::info(
        "Hot-restarted tray daemon (skipping redundant boot hardware replay)",
    );
}

#[cfg(feature = "auto-theme-p5")]
fn auto_theme_event(hwnd: HWND, event: crate::features::auto_theme::tray::Event) {
    crate::features::auto_theme::tray::event(hwnd, event);
}

fn init_tray_window(icon_path: &Path, register_win32_icon: bool) {
    let cls = w!("MagicDeckTrayHost");
    let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
    let wc = WNDCLASSW {
        lpfnWndProc: Some(tray_wnd_proc),
        hInstance: hinst.into(),
        lpszClassName: cls,
        ..Default::default()
    };
    unsafe {
        RegisterClassW(&wc);
    }

    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            cls,
            w!("MagicDeck"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            hinst,
            None,
        )
    }
    .unwrap_or_default();

    if hwnd.0.is_null() && tray_restart_needs_ready() {
        crate::maintenance::logger::error("Failed to create replacement tray host window");
        std::process::exit(1);
    }
    MSG_HWND.store(hwnd.0 as isize, Ordering::SeqCst);

    let tb_msg = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    TASKBAR_CREATED_MSG.store(tb_msg, Ordering::SeqCst);
    unsafe {
        let _ = ChangeWindowMessageFilterEx(hwnd, WM_APP_TRAY, MSGFLT_ALLOW, None);
        let _ = ChangeWindowMessageFilterEx(hwnd, WM_COPYDATA, MSGFLT_ALLOW, None);
        if tb_msg != 0 {
            let _ = ChangeWindowMessageFilterEx(hwnd, tb_msg, MSGFLT_ALLOW, None);
        }
    }

    let classic_icon_registered = if register_win32_icon {
        tray_menu::sync_classic_menu_theme();
        let hicon = load_small_tray_icon(icon_path);
        if hicon.0.is_null() && tray_restart_needs_ready() {
            crate::maintenance::logger::error("Failed to load replacement tray icon");
            std::process::exit(1);
        }
        TRAY_ICON_HANDLE.store(hicon.0 as isize, Ordering::SeqCst);
        add_tray_icon(hwnd)
    } else {
        false
    };
    tray_menu::mark_dirty();

    unsafe {
        let mut notifies = POWER_NOTIFIES.lock().unwrap_or_else(|e| e.into_inner());
        for guid in [
            GUID_ACDC_POWER_SOURCE,
            GUID_POWERSCHEME_PERSONALITY,
            GUID_POWER_SAVING_STATUS,
            GUID_BATTERY_PERCENTAGE_REMAINING,
            GUID_CONSOLE_DISPLAY_STATE,
        ] {
            if let Ok(pn) = RegisterPowerSettingNotification(
                HANDLE(hwnd.0),
                &guid,
                windows::Win32::UI::WindowsAndMessaging::DEVICE_NOTIFY_WINDOW_HANDLE,
            ) {
                notifies.push(pn.0);
            }
        }
        if let Ok(wts) = windows::Win32::System::LibraryLoader::LoadLibraryW(w!("wtsapi32.dll")) {
            WTS_MODULE_HANDLE.store(wts.0 as isize, Ordering::SeqCst);
            if let Some(p) = windows::Win32::System::LibraryLoader::GetProcAddress(
                wts,
                windows::core::s!("WTSRegisterSessionNotification"),
            ) {
                type WtsRegFn = unsafe extern "system" fn(HWND, u32) -> i32;
                let reg: WtsRegFn = std::mem::transmute(p);
                let _ = reg(hwnd, 0);
            }
        }
        let _ = SetTimer(hwnd, TIMER_IDLE_TRIM, 2500, None);
    }
    sync_timers(hwnd);

    let hwnd_raw = hwnd.0 as isize;
    crate::ui::game_hud::register_host_hwnd(hwnd_raw);
    crate::ui::game_hud::sync_hotkey(hwnd);
    let group = win32::wait_for_named_events(vec![
        (
            "Local\\MagicDeckShow",
            Box::new(move || unsafe {
                let _ = PostMessageW(
                    HWND(hwnd_raw as *mut _),
                    WM_APP_SHOW_MAIN,
                    WPARAM(0),
                    LPARAM(0),
                );
            }),
        ),
        (
            "Local\\MagicDeckRefresh",
            Box::new(move || unsafe {
                // UI-originated changes already refresh the window. Don't echo them back.
                let _ = PostMessageW(
                    HWND(hwnd_raw as *mut _),
                    WM_APP_REFRESH,
                    WPARAM(1),
                    LPARAM(0),
                );
            }),
        ),
        (
            "Local\\MagicDeckPopupRefresh",
            Box::new(move || unsafe {
                let _ = PostMessageW(
                    HWND(hwnd_raw as *mut _),
                    WM_APP_POPUP_REFRESH,
                    WPARAM(0),
                    LPARAM(0),
                );
            }),
        ),
        (
            "Local\\MagicDeckGameSync",
            Box::new(move || unsafe {
                // UI-originated game config sync; don't echo back to UI.
                let _ = PostMessageW(
                    HWND(hwnd_raw as *mut _),
                    WM_APP_GAME_CONFIG_SYNC,
                    WPARAM(1),
                    LPARAM(0),
                );
            }),
        ),
        (
            "Local\\MagicDeckBlackCurtain",
            Box::new(move || unsafe {
                let _ = PostMessageW(
                    HWND(hwnd_raw as *mut _),
                    WM_APP_BLACK_CURTAIN,
                    WPARAM(0),
                    LPARAM(0),
                );
            }),
        ),
        (
            "Local\\MagicDeckHudSync",
            Box::new(move || unsafe {
                let _ = PostMessageW(
                    HWND(hwnd_raw as *mut _),
                    crate::ui::game_hud::WM_APP_GAME_HUD_SYNC,
                    WPARAM(0),
                    LPARAM(0),
                );
            }),
        ),
        (
            "Local\\MagicDeckHudPreviewOn",
            Box::new(move || unsafe {
                let _ = PostMessageW(
                    HWND(hwnd_raw as *mut _),
                    crate::ui::game_hud::WM_APP_GAME_HUD_PREVIEW,
                    WPARAM(1),
                    LPARAM(0),
                );
            }),
        ),
        (
            "Local\\MagicDeckHudPreviewOff",
            Box::new(move || unsafe {
                let _ = PostMessageW(
                    HWND(hwnd_raw as *mut _),
                    crate::ui::game_hud::WM_APP_GAME_HUD_PREVIEW,
                    WPARAM(0),
                    LPARAM(0),
                );
            }),
        ),
        (
            win32::TRAY_RESTART_EVENT,
            Box::new(move || unsafe {
                let _ = PostMessageW(
                    HWND(hwnd_raw as *mut _),
                    WM_APP_RESTART_TRAY,
                    WPARAM(0),
                    LPARAM(0),
                );
            }),
        ),
        (
            "Local\\MagicDeckTrayQuit",
            Box::new(move || unsafe {
                let _ = PostMessageW(HWND(hwnd_raw as *mut _), WM_APP_QUIT, WPARAM(0), LPARAM(0));
            }),
        ),
        (
            "Local\\MagicDeckQuit",
            Box::new(move || unsafe {
                let _ = PostMessageW(HWND(hwnd_raw as *mut _), WM_APP_QUIT, WPARAM(0), LPARAM(0));
            }),
        ),
    ]);
    if group.is_none() && tray_restart_needs_ready() {
        crate::maintenance::logger::error("Failed to start replacement tray event listener");
        std::process::exit(1);
    }
    if let Ok(mut slot) = TRAY_EVENTS.lock() {
        *slot = group;
    }

    crate::features::app_profiles::reconcile_recovery_journal_on_startup();
    crate::features::app_profiles::resume_watcher_host();
    keep_awake::resume_if_needed();
    crate::features::popup_blocker::reconcile_pause_on_startup();
    win32::spawn_bg("md-startup-recover", || {
        if !win32::is_elevated() {
            let plugged = win32::get_power_state().plugged_in;
            if let Err(err) = charge_limit::reconcile_charge_once_on_startup(plugged) {
                osd_window::post_popup(
                    osd_window::PopupIcon::Warning,
                    "需要管理员权限恢复充电保护",
                    Some(err),
                    None,
                );
            }
        }
    });

    hotkeys::register_open_main(move || unsafe {
        let _ = PostMessageW(
            HWND(hwnd_raw as *mut _),
            WM_APP_SHOW_MAIN,
            WPARAM(0),
            LPARAM(0),
        );
    });
    hotkeys::start_bios_key_listener(move || unsafe {
        let _ = PostMessageW(
            HWND(hwnd_raw as *mut _),
            WM_APP_REFRESH,
            WPARAM(0),
            LPARAM(0),
        );
    });
    if crate::features::app_profiles::is_enabled() {
        crate::features::app_profiles::start_watcher();
    }
    if crate::features::popup_blocker::should_run_watcher() {
        crate::features::popup_blocker::start_watcher();
    }
    #[cfg(feature = "auto-theme-p5")]
    auto_theme_event(hwnd, crate::features::auto_theme::tray::Event::Startup);
    if classic_icon_registered {
        post_tray_restart_ready(hwnd);
    }
}

fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn sync_timers(hwnd: HWND) {
    if hwnd.0.is_null() {
        return;
    }
    unsafe {
        if schedule::is_enabled()
            && win32::is_elevated()
            && crate::features::keyboard_light::is_supported()
        {
            let ms = schedule::ms_until_next_hour(chrono::Local::now().naive_local());
            let desired_target = now_epoch_ms().saturating_add(ms as u64);
            let armed_target = TIMER_SCHEDULE_TARGET_MS.load(Ordering::Relaxed);
            if armed_target == 0 || armed_target.abs_diff(desired_target) > 2_000 {
                let _ = SetTimer(hwnd, TIMER_SCHEDULE, ms, None);
                TIMER_SCHEDULE_TARGET_MS.store(desired_target, Ordering::Relaxed);
            }
        } else if TIMER_SCHEDULE_TARGET_MS.swap(0, Ordering::Relaxed) != 0 {
            let _ = KillTimer(hwnd, TIMER_SCHEDULE);
        }

        #[cfg(feature = "ui-winui")]
        {
            let want_tip = REACTOR_TRAY_ACTIVE.load(Ordering::Relaxed)
                && !SESSION_LOCKED.load(Ordering::Relaxed)
                && !DISPLAY_OFF.load(Ordering::Relaxed);
            if want_tip {
                if !TIMER_TOOLTIP_ARMED.swap(true, Ordering::SeqCst) {
                    let _ = SetTimer(hwnd, TIMER_TOOLTIP, TOOLTIP_CHECK_MS, None);
                }
            } else if TIMER_TOOLTIP_ARMED.swap(false, Ordering::SeqCst) {
                let _ = KillTimer(hwnd, TIMER_TOOLTIP);
            }
        }
    }
}

fn cleanup_tray_host(hwnd: HWND) {
    crate::maintenance::logger::info("Exiting MagicDeck tray daemon");
    #[cfg(feature = "auto-theme-p5")]
    auto_theme_event(hwnd, crate::features::auto_theme::tray::Event::Exit);
    stop_watchers();
    TIMER_SCHEDULE_TARGET_MS.store(0, Ordering::SeqCst);
    #[cfg(feature = "ui-winui")]
    TIMER_TOOLTIP_ARMED.store(false, Ordering::SeqCst);
    let h = MSG_HWND.swap(0, Ordering::SeqCst);
    let target = if !hwnd.0.is_null() {
        hwnd
    } else {
        HWND(h as *mut _)
    };
    if !target.0.is_null() {
        crate::ui::game_hud::unregister_hotkey(target);
        if !REACTOR_TRAY_ACTIVE.load(Ordering::Relaxed) {
            remove_tray_icon(target);
        }
        unsafe {
            let _ = KillTimer(target, TIMER_SCHEDULE);
            let _ = KillTimer(target, TIMER_IDLE_TRIM);
            let _ = KillTimer(target, TIMER_TRAY_RETRY);
            #[cfg(feature = "ui-winui")]
            let _ = KillTimer(target, TIMER_TOOLTIP);
            let _ = DestroyWindow(target);
        }
    }
    let icon_raw = TRAY_ICON_HANDLE.swap(0, Ordering::SeqCst);
    if icon_raw != 0 {
        unsafe {
            let _ = DestroyIcon(HICON(icon_raw as *mut _));
        }
    }
}

fn fast_exit_tray(hwnd: HWND) {
    cleanup_tray_host(hwnd);
    unsafe {
        PostQuitMessage(0);
        let _ = windows::Win32::System::Threading::TerminateProcess(
            windows::Win32::System::Threading::GetCurrentProcess(),
            0,
        );
    }
}

fn check_battery_alerts() {
    if !win32::is_active_console_session() {
        return;
    }
    let p = win32::get_power_state();
    let Some(pct) = p.percent else {
        return;
    };
    crate::features::keyboard_light::on_battery_level_check(p.plugged_in, pct);
    if p.plugged_in {
        *LOW_BATT_NOTIFIED.lock().unwrap_or_else(|e| e.into_inner()) = false;
        let charge_once =
            registry::read_hkcu_flag(registry::H_SUPER_KEY, "Charge.Once").unwrap_or(false);
        if charge_once && pct >= 100 {
            let mut full_flag = FULL_BATT_NOTIFIED.lock().unwrap_or_else(|e| e.into_inner());
            if !*full_flag {
                *full_flag = true;
                osd_window::post_popup(
                    osd_window::PopupIcon::Done,
                    t("Battery fully charged"),
                    Some("100%".into()),
                    None,
                );
            }
        } else if pct < 98 {
            *FULL_BATT_NOTIFIED.lock().unwrap_or_else(|e| e.into_inner()) = false;
        }
    } else {
        *FULL_BATT_NOTIFIED.lock().unwrap_or_else(|e| e.into_inner()) = false;
        if pct <= 20 {
            let mut low_flag = LOW_BATT_NOTIFIED.lock().unwrap_or_else(|e| e.into_inner());
            if !*low_flag {
                *low_flag = true;
                let pct_s = format!("{pct}%");
                osd_window::post_popup(
                    osd_window::PopupIcon::Warning,
                    t("Low battery"),
                    Some(pct_s),
                    None,
                );
            }
        } else if pct >= 25 {
            *LOW_BATT_NOTIFIED.lock().unwrap_or_else(|e| e.into_inner()) = false;
        }
    }
}

#[derive(Default)]
struct PowerCoordState {
    last_observed: Option<bool>,
    last_applied: Option<bool>,
    pending_resume: bool,
    pending_acdc: bool,
    running: bool,
}

impl PowerCoordState {
    fn initialize(&mut self, plugged: bool) {
        self.last_observed = Some(plugged);
        self.last_applied = Some(plugged);
    }

    fn observe(&mut self, plugged: bool) -> bool {
        if self.last_observed == Some(plugged) {
            return false;
        }
        self.last_observed = Some(plugged);
        self.pending_acdc = true;
        true
    }

    fn take_batch(&mut self) -> Option<PowerBatch> {
        if !self.pending_resume && !self.pending_acdc {
            return None;
        }
        self.pending_acdc = false;
        Some(PowerBatch {
            resume: std::mem::take(&mut self.pending_resume),
            last_applied: self.last_applied,
        })
    }
}

struct PowerBatch {
    resume: bool,
    last_applied: Option<bool>,
}

impl PowerBatch {
    fn run(
        &self,
        coord: &Mutex<PowerCoordState>,
        prepare: impl FnOnce(bool),
        read_source: impl FnOnce() -> bool,
        transition: impl FnOnce(bool),
        unchanged_resume: impl FnOnce(bool),
    ) -> bool {
        prepare(self.resume);
        // The message is a wakeup, not an authoritative target. Sample after
        // debounce or resume work, even if both events arrived together.
        let actual = {
            let mut st = coord.lock().unwrap_or_else(|e| e.into_inner());
            let plugged = read_source();
            // A resume may discover an unplug without a broadcast. Record it
            // now so a replug during dispatch won't look like a duplicate.
            st.last_observed = Some(plugged);
            plugged
        };
        if self.last_applied != Some(actual) {
            transition(actual);
        } else if self.resume {
            unchanged_resume(actual);
        } else {
            return false;
        }
        // Do not overwrite observations or pending work received during dispatch.
        coord.lock().unwrap_or_else(|e| e.into_inner()).last_applied = Some(actual);
        true
    }
}

fn init_power_source() {
    let plugged = win32::get_power_state().plugged_in;
    power_coord()
        .0
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .initialize(plugged);
}

fn power_coord() -> &'static (Mutex<PowerCoordState>, Condvar) {
    static COORD: OnceLock<(Mutex<PowerCoordState>, Condvar)> = OnceLock::new();
    COORD.get_or_init(|| (Mutex::new(PowerCoordState::default()), Condvar::new()))
}

fn ensure_power_coord_running(g: &mut PowerCoordState) {
    if g.running {
        return;
    }
    g.running = true;
    let spawned = std::thread::Builder::new()
        .name("md-power-coord".into())
        .spawn(|| {
            win32::opt_out_thread_efficiency_mode(true);
            let (lock, cvar) = power_coord();
            loop {
                let batch = {
                    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if let Some(batch) = st.take_batch() {
                            break batch;
                        }
                        st = cvar.wait(st).unwrap_or_else(|e| e.into_inner());
                    }
                };
                let handled = batch.run(
                    lock,
                    |resume| {
                        if resume {
                            execute_system_resume_serialized();
                        } else {
                            std::thread::sleep(std::time::Duration::from_millis(450));
                        }
                    },
                    || win32::get_power_state().plugged_in,
                    |plugged| execute_power_transition_serialized(plugged, batch.resume),
                    execute_unchanged_resume,
                );
                if handled {
                    notify_refresh();
                }
            }
        });
    if let Err(err) = spawned {
        g.running = false;
        crate::maintenance::logger::warn(&format!("Power coordinator start failed: {err}"));
    }
}

fn on_system_resume() {
    if !win32::is_active_console_session() {
        return;
    }
    static LAST_RESUME: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    {
        let mut g = LAST_RESUME.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(5)) {
            return;
        }
        *g = Some(std::time::Instant::now());
    }
    crate::maintenance::logger::info(
        "System resumed from sleep; queueing serialized hardware restore",
    );
    let (lock, cvar) = power_coord();
    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
    st.pending_resume = true;
    ensure_power_coord_running(&mut st);
    cvar.notify_one();
}

fn on_power_change() {
    if !win32::is_active_console_session() {
        return;
    }
    let (lock, cvar) = power_coord();
    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
    let plugged = win32::get_power_state().plugged_in;
    if st.observe(plugged) {
        // Protect AC preferences from EC events immediately, before debounce.
        crate::features::performance_mode::note_power_transition(plugged);
    } else if st.running || (!st.pending_acdc && !st.pending_resume) {
        return;
    }
    ensure_power_coord_running(&mut st);
    cvar.notify_one();
}

fn execute_system_resume_serialized() {
    std::thread::sleep(std::time::Duration::from_millis(1500));
    if win32::is_elevated() {
        crate::features::cooling::apply_startup();
        if let Some(_guard) = crate::features::app_profiles::automatic_settings_guard() {
            crate::features::gpu_oc::apply_startup();
        }
        if crate::features::keyboard_light::is_supported() {
            if crate::features::keyboard_light::is_theme_enabled() {
                let _ = crate::features::keyboard_light::reconcile_theme(false);
            } else if schedule::is_enabled() {
                let _ = schedule::tick();
            } else if let Some(chosen) =
                registry::read_hkcu_string(registry::H_SUPER_KEY, "Light.Chosen")
            {
                if crate::features::keyboard_light::read_effective_mode().as_deref()
                    != Some(chosen.as_str())
                {
                    let _ = crate::features::keyboard_light::apply_mode_automated(&chosen);
                }
            }
        }
        let _ = crate::features::devices::sync_touchpad_with_mouse(false);
    }
    touchpad::reapply();
}

fn reconcile_charge_power_event(plugged: bool, resumed: bool) {
    let result = if resumed && win32::is_elevated() {
        charge_limit::restore_on_startup(plugged)
    } else {
        charge_limit::reconcile_charge_once_on_startup(plugged).map(|_| ())
    };
    if let Err(err) = result {
        crate::maintenance::logger::warn(&format!("Charge recovery: {err}"));
        osd_window::post_popup(
            osd_window::PopupIcon::Warning,
            "恢复原充电方案失败",
            Some(err),
            None,
        );
    }
}

fn execute_unchanged_resume(plugged: bool) {
    reconcile_charge_power_event(plugged, true);
    if let Some(_guard) = crate::features::app_profiles::automatic_settings_guard() {
        let _ = crate::features::gpu_mux::sync_for_power_source_sync(plugged);
        let _ = crate::features::power_tuning::apply_refresh_for_power_source(plugged);
        if plugged {
            let _ = crate::features::performance_mode::restore_ac_preference_on_boot_or_resume();
        } else {
            let _ = crate::features::performance_mode::sync_from_bios();
        }
    } else if !plugged && crate::features::app_profiles::protect_game_settings() {
        crate::features::gpu_mux::note_deferred_power_unplug();
    }
    crate::features::app_profiles::on_power_source_change();
}

fn execute_power_transition_serialized(target_plugged: bool, resumed: bool) {
    crate::features::performance_mode::note_power_transition(target_plugged);
    let restored_perf = if let Some(_guard) =
        crate::features::app_profiles::automatic_settings_guard()
    {
        let _ = crate::features::gpu_mux::sync_for_power_source_sync(target_plugged);
        let _ = crate::features::power_tuning::apply_refresh_for_power_source(target_plugged);
        // Extended auto-saver also writes turbo and display brightness.
        crate::features::power_tuning::handle_power_source_change(target_plugged);
        crate::features::performance_mode::handle_power_source_change(target_plugged)
    } else {
        if !target_plugged && crate::features::app_profiles::protect_game_settings() {
            crate::features::gpu_mux::note_deferred_power_unplug();
        }
        None
    };
    crate::features::app_profiles::on_power_source_change();
    reconcile_charge_power_event(target_plugged, resumed);

    let live = win32::get_power_state();
    let pct_str = live.percent.map(|v| format!(" · {v}%")).unwrap_or_default();
    let hz_str = win32::get_built_in_display_info()
        .and_then(|i| i.current_hz)
        .map(|hz| {
            let s = hz.to_string();
            tf("{0} Hz", &[&s])
        });

    if target_plugged {
        let mut detail_parts: Vec<String> = Vec::new();
        let charge_once =
            registry::read_hkcu_flag(registry::H_SUPER_KEY, "Charge.Once").unwrap_or(false);
        let preset = registry::read_hkcu_string(registry::H_SUPER_KEY, "Charge.Current")
            .or_else(|| registry::read_hkcu_string(registry::H_SUPER_KEY, "Charge.Chosen"));
        let custom_end = charge_limit::read_custom_profile().map(|p| p.end);
        let ec_end = charge_limit::read_ec_window().1;
        let target_pct = charge_limit::effective_target_percent(
            charge_once,
            preset.as_deref(),
            custom_end,
            ec_end,
        );

        if let Some(cur_pct) = live.percent {
            if cur_pct >= target_pct && target_pct < 100 {
                detail_parts.push(format!("已达充电阈值 {target_pct}%"));
            } else if cur_pct < target_pct {
                let mut watts = crate::native::wmi::query_battery_watts();
                if watts.is_none_or(|w| w.abs() < 1.5) {
                    std::thread::sleep(std::time::Duration::from_millis(450));
                    watts = crate::native::wmi::query_battery_watts();
                }
                if let (Some(bh), Some(w)) = (win32::read_battery_health(), watts) {
                    if let Some(total_mins) =
                        charge_limit::estimate_charge_minutes(cur_pct, target_pct, bh.full_mwh, w)
                    {
                        let target_s = target_pct.to_string();
                        if total_mins >= 60 {
                            let hs = (total_mins / 60).to_string();
                            let ms = (total_mins % 60).to_string();
                            detail_parts.push(tf("{0} h {1} min to {2}%", &[&hs, &ms, &target_s]));
                        } else if total_mins > 0 {
                            let ms = total_mins.to_string();
                            detail_parts.push(tf("{0} min to {1}%", &[&ms, &target_s]));
                        }
                    }
                }
            }
        }
        if let Some(hz) = hz_str {
            detail_parts.push(hz);
        }
        if let Some((mode, gear)) = restored_perf {
            match mode {
                "Hunter" => {
                    let g =
                        gear.unwrap_or_else(crate::features::performance_mode::current_hunter_gear);
                    detail_parts.push(format!("已恢复狂战 {g} 档"));
                }
                "Performance" => detail_parts.push("已恢复高能模式".into()),
                _ => {}
            }
        }
        let detail = (!detail_parts.is_empty()).then(|| detail_parts.join(" · "));
        osd_window::post_popup(
            osd_window::PopupIcon::BatteryCharging,
            format!("{}{}", t("Charging"), pct_str),
            detail,
            None,
        );
    } else {
        let mut detail_parts: Vec<String> = Vec::new();
        if let Some(hz) = hz_str {
            detail_parts.push(hz);
        }
        let detail = (!detail_parts.is_empty()).then(|| detail_parts.join(" · "));
        osd_window::post_popup(
            osd_window::PopupIcon::Battery,
            format!("{}{}", t("On battery"), pct_str),
            detail,
            None,
        );
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let tb_msg = TASKBAR_CREATED_MSG.load(Ordering::Relaxed);
    if tb_msg != 0 && msg == tb_msg {
        if !REACTOR_TRAY_ACTIVE.load(Ordering::Relaxed) && add_tray_icon(hwnd) {
            post_tray_restart_ready(hwnd);
        }
        #[cfg(feature = "auto-theme-p5")]
        auto_theme_event(
            hwnd,
            crate::features::auto_theme::tray::Event::ExplorerReady,
        );
        return LRESULT(0);
    }

    match msg {
        WM_APP_TRAY => {
            const NIN_KEYSELECT_VAL: u32 = NIN_SELECT + 1;
            let ev = (lparam.0 as usize & 0xFFFF) as u32;
            match ev {
                NIN_SELECT | NIN_KEYSELECT_VAL | WM_LBUTTONUP => {
                    open_or_focus_main_window(None);
                }
                WM_CONTEXTMENU | WM_RBUTTONUP => {
                    if MENU_OPEN
                        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                    {
                        if tray_menu::is_dirty() {
                            request_menu_refresh_async();
                        }
                        let chosen = tray_menu::show_classic_context_menu(hwnd);
                        MENU_OPEN.store(false, Ordering::SeqCst);
                        if let Some(key) = chosen {
                            crate::maintenance::logger::info(&format!("Tray command: {key}"));
                            handle_tray_cmd(&key, hwnd);
                            tray_menu::mark_dirty();
                            request_menu_refresh_async();
                        }
                    }
                }
                WM_MBUTTONUP if middle_click_should_trim(ev, tray_middle_trim_enabled()) => {
                    start_tray_memory_trim();
                }
                WM_MOUSEMOVE => {
                    spawn_tooltip_refresh_throttled(false);
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_APP_SHOW_MAIN => {
            let pending = crate::runtime::launch::take_pending_page();
            open_or_focus_main_window(pending.as_deref());
            LRESULT(0)
        }
        WM_APP_POPUP_REFRESH => {
            win32::spawn_bg("md-popup-sync", crate::features::popup_blocker::sync_watcher);
            tray_menu::mark_dirty();
            post_menu_sync(hwnd);
            LRESULT(0)
        }
        WM_APP_UI_ONLY_REFRESH => {
            tray_menu::mark_dirty();
            post_menu_sync(hwnd);
            win32::signal_show_event("Local\\MagicDeckUiRefresh");
            LRESULT(0)
        }
        WM_APP_GAME_SESSION_CHANGED => {
            sync_timers(hwnd);
            tray_menu::mark_dirty();
            post_menu_sync(hwnd);
            win32::signal_show_event("Local\\MagicDeckUiRefresh");
            LRESULT(0)
        }
        WM_APP_GAME_CONFIG_SYNC => {
            crate::features::app_profiles::sync_watcher();
            crate::ui::game_hud::sync_hotkey(hwnd);
            crate::ui::game_hud::sync_now();
            sync_timers(hwnd);
            tray_menu::mark_dirty();
            post_menu_sync(hwnd);
            if wparam.0 == 0 {
                win32::signal_show_event("Local\\MagicDeckUiRefresh");
            }
            LRESULT(0)
        }
        #[cfg(feature = "ui-winui")]
        WM_APP_MENU_SYNC => {
            let snapshot = tray_menu::menu_snapshot();
            let changed = LAST_REACTOR_MENU_ENTRIES
                .lock()
                .map(|mut g| {
                    if g.as_ref() == Some(&snapshot) {
                        false
                    } else {
                        *g = Some(snapshot);
                        true
                    }
                })
                .unwrap_or(true);
            if changed {
                send_tray_msg(TrayMsg::RefreshMenu);
            }
            LRESULT(0)
        }
        WM_APP_REFRESH => {
            autostart::invalidate_cache();
            crate::features::power_tuning::invalidate_state_cache();
            keep_awake::sync_host();
            if !REACTOR_TRAY_ACTIVE.load(Ordering::Relaxed) {
                tray_menu::sync_classic_menu_theme();
            }
            sync_watchers();
            #[cfg(feature="auto-theme-p5")]
            auto_theme_event(hwnd,crate::features::auto_theme::tray::Event::ConfigOrRefresh);
            sync_timers(hwnd);
            crate::ui::game_hud::sync_hotkey(hwnd);
            crate::ui::game_hud::sync_now();
            tray_menu::mark_dirty();
            post_menu_sync(hwnd);
            if wparam.0 == 0 {
                win32::signal_show_event("Local\\MagicDeckUiRefresh");
            }
            LRESULT(0)
        }
        crate::ui::game_hud::WM_APP_GAME_HUD_SYNC => {
            #[cfg(feature="auto-theme-p5")]
            auto_theme_event(hwnd,crate::features::auto_theme::tray::Event::GameChanged);
            crate::ui::game_hud::sync_now();
            LRESULT(0)
        }
        crate::ui::game_hud::WM_APP_GAME_HUD_PREVIEW => {
            crate::ui::game_hud::set_preview(wparam.0 != 0);
            LRESULT(0)
        }
        0x0312 /* WM_HOTKEY */ if wparam.0 == crate::ui::game_hud::HOTKEY_ID_HUD_TOGGLE as usize => {
            crate::ui::game_hud::toggle_manual_hide();
            LRESULT(0)
        }
        WM_APP_SHOW_OSD => {
            osd_window::flush_pending();
            LRESULT(0)
        }
        WM_COPYDATA => {
            if lparam.0 == 0 {
                return LRESULT(0);
            }
            let cds = unsafe { &*(lparam.0 as *const COPYDATASTRUCT) };
            if cds.dwData == COPYDATA_OSD_MAGIC && !cds.lpData.is_null()
                && (1..=65536).contains(&cds.cbData)
            {
                let bytes = unsafe {
                    std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize)
                };
                // Acknowledge the copy before rendering, which may need a screen capture.
                if osd_window::enqueue_pending_json(bytes)
                    && PostMessageW(hwnd, WM_APP_SHOW_OSD, WPARAM(0), LPARAM(0)).is_ok()
                {
                    return LRESULT(1);
                }
            }
            LRESULT(0)
        }
        WM_APP_BLACK_CURTAIN => {
            display::toggle_black_curtain();
            LRESULT(0)
        }
        WM_APP_RESTART_TRAY => {
            #[cfg(feature = "ui-winui")]
            if REACTOR_TRAY_ACTIVE.load(Ordering::Relaxed) {
                send_tray_msg(TrayMsg::Restart);
                return LRESULT(0);
            }
            if prepare_tray_restart() {
                fast_exit_tray(hwnd);
            }
            LRESULT(0)
        }
        WM_APP_RESTART_READY => {
            signal_tray_restart_ready();
            LRESULT(0)
        }
        WM_APP_QUIT => {
            // Forward the UI-specific quit event unconditionally
            // because Local\MagicDeckQuit is auto-reset and releases only one waiting process.
            let _ = win32::signal_show_event(crate::runtime::launch::UI_QUIT_EVENT);
            fast_exit_tray(hwnd);
            LRESULT(0)
        }
        WM_APP_TOOLTIP => {
            if let Some(tip) = PENDING_TOOLTIP.lock().ok().and_then(|mut g| g.take()) {
                #[cfg(feature = "ui-winui")]
                if REACTOR_TRAY_ACTIVE.load(Ordering::Relaxed) {
                    let clean = sanitize_reactor_tooltip(&tip);
                    let changed = LAST_TOOLTIP_TEXT
                        .lock()
                        .map(|mut g| {
                            if g.as_deref() == Some(clean.as_str()) {
                                false
                            } else {
                                *g = Some(clean.clone());
                                true
                            }
                        })
                        .unwrap_or(true);
                    if changed {
                        send_tray_msg(TrayMsg::SetTooltip(clean));
                    }
                } else {
                    update_tray_tooltip(hwnd, &tip);
                }
                #[cfg(not(feature = "ui-winui"))]
                update_tray_tooltip(hwnd, &tip);
            }
            LRESULT(0)
        }
        WM_POWERBROADCAST => {
            const PBT_APMSUSPEND: usize = 0x0004;
            const PBT_APMRESUMESUSPEND: usize = 0x0007;
            const PBT_APMPOWERSTATUSCHANGE: usize = 0x000A;
            const PBT_APMRESUMEAUTOMATIC: usize = 0x0012;
            const PBT_POWERSETTINGCHANGE: usize = 0x8013;

            match wparam.0 {
                PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => {
                    DISPLAY_OFF.store(false, Ordering::SeqCst);
                    tray_menu::mark_dirty();
                    post_menu_sync(hwnd);
                    win32::spawn_bg("md-popup-pause", crate::features::popup_blocker::reconcile_pause_expiry);
                    on_system_resume();
                    #[cfg(feature="auto-theme-p5")]
                    auto_theme_event(hwnd,crate::features::auto_theme::tray::Event::Resume);
                    sync_timers(hwnd);
                }
                PBT_APMSUSPEND => {
                    #[cfg(feature="auto-theme-p5")]
                    auto_theme_event(hwnd,crate::features::auto_theme::tray::Event::Suspend);
                }
                PBT_POWERSETTINGCHANGE if lparam.0 != 0 => {
                    let setting = unsafe { &*(lparam.0 as *const PowerBroadcastSetting) };
                    let guid = setting.power_setting;
                    if guid == GUID_CONSOLE_DISPLAY_STATE {
                        let off = setting.data_length >= 1 && setting.data[0] == 0;
                        DISPLAY_OFF.store(off, Ordering::SeqCst);
                        sync_timers(hwnd);
                    } else if guid == GUID_BATTERY_PERCENTAGE_REMAINING {
                        tray_menu::mark_dirty();
                        post_menu_sync(hwnd);
                        win32::spawn_bg("md-batt-alert", check_battery_alerts);
                    } else if guid == GUID_ACDC_POWER_SOURCE {
                        tray_menu::mark_dirty();
                        post_menu_sync(hwnd);
                        on_power_change();
                        win32::spawn_bg("md-batt-alert", check_battery_alerts);
                    } else if guid == GUID_POWERSCHEME_PERSONALITY {
                        tray_menu::mark_dirty();
                        post_menu_sync(hwnd);
                        if !crate::features::power_tuning::is_recent_own_power_write() {
                            crate::features::app_profiles::on_power_source_change();
                        }
                    } else if guid == GUID_POWER_SAVING_STATUS {
                        tray_menu::mark_dirty();
                        post_menu_sync(hwnd);
                        crate::features::app_profiles::on_power_source_change();
                    }
                }
                PBT_APMPOWERSTATUSCHANGE => {
                    tray_menu::mark_dirty();
                    post_menu_sync(hwnd);
                    on_power_change();
                    win32::spawn_bg("md-batt-alert", check_battery_alerts);
                }
                _ => {}
            }
            LRESULT(1)
        }
        0x02B1 => {
            #[cfg(feature="auto-theme-p5")]
            auto_theme_event(hwnd,match wparam.0{
                7=>crate::features::auto_theme::tray::Event::Locked,
                8=>crate::features::auto_theme::tray::Event::Unlocked,
                _=>crate::features::auto_theme::tray::Event::SessionChanged
            });
            tray_menu::mark_dirty();
            post_menu_sync(hwnd);
            if wparam.0 == 7 {
                SESSION_LOCKED.store(true, Ordering::SeqCst);
                sync_timers(hwnd);
                win32::spawn_bg("md-kb-lock", || {
                    crate::features::keyboard_light::on_session_lock_change(true);
                });
            } else if wparam.0 == 8 {
                SESSION_LOCKED.store(false, Ordering::SeqCst);
                sync_timers(hwnd);
                win32::spawn_bg("md-session-unlock", || {
                    crate::features::popup_blocker::reconcile_pause_expiry();
                    crate::features::keyboard_light::on_session_lock_change(false);
                    if win32::is_elevated()
                        && !crate::features::app_profiles::protect_game_settings()
                        && !win32::get_power_state().plugged_in
                    {
                        // Let Winlogon -> Default desktop transition settle before ChangeDisplaySettingsExW.
                        std::thread::sleep(std::time::Duration::from_millis(400));
                        if !win32::get_power_state().plugged_in {
                            if let Some(_guard) =
                                crate::features::app_profiles::automatic_settings_guard()
                            {
                                let _ =
                                    crate::features::power_tuning::apply_refresh_for_power_source(
                                        false,
                                    );
                                notify_refresh();
                            }
                        }
                    }
                });
            }
            LRESULT(0)
        }
        WM_SETTINGCHANGE => {
            if !REACTOR_TRAY_ACTIVE.load(Ordering::Relaxed) {
                tray_menu::sync_classic_menu_theme();
            }
            #[cfg(feature="auto-theme-p5")]
            auto_theme_event(hwnd,crate::features::auto_theme::tray::Event::ThemeChanged);
            if crate::features::keyboard_light::is_theme_enabled() {
                std::thread::spawn(|| {
                    if crate::features::keyboard_light::reconcile_theme(false) {
                        notify_refresh();
                    }
                });
            }
            LRESULT(0)
        }
        0x007E /* WM_DISPLAYCHANGE */ | 0x02E0 /* WM_DPICHANGED */ => {
            osd_window::invalidate_display_cache();
            crate::ui::game_hud::invalidate_display_cache();
            tray_menu::mark_dirty();
            post_menu_sync(hwnd);
            win32::signal_show_event("Local\\MagicDeckUiRefresh");
            LRESULT(0)
        }
        0x0219 /* WM_DEVICECHANGE */ => {
            tray_menu::mark_dirty();
            post_menu_sync(hwnd);
            static SYNC: Mutex<RefreshQueue> = Mutex::new(RefreshQueue { running: false, pending: false });
            if SYNC.lock().unwrap_or_else(|e| e.into_inner()).request(true) {
                win32::spawn_bg("md-dev-sync", || loop {
                    let _ = devices::sync_touchpad_with_mouse(true);
                    if !SYNC.lock().unwrap_or_else(|e| e.into_inner()).finish() {
                        break;
                    }
                });
            }
            sync_timers(hwnd);
            LRESULT(0)
        }
        #[cfg(feature="auto-theme-p5")]
        crate::features::auto_theme::tray::LOCATION_READY_MSG=>{
            auto_theme_event(hwnd,crate::features::auto_theme::tray::Event::LocationComplete);
            LRESULT(0)
        }
        #[cfg(feature="auto-theme-p5")]
        0x001E /* WM_TIMECHANGE */=>{
            auto_theme_event(hwnd,crate::features::auto_theme::tray::Event::ClockChanged);
            LRESULT(0)
        }
        #[cfg(feature="auto-theme-p5")]
        WM_TIMER if wparam.0==crate::features::auto_theme::tray::TIMER_ID=>{
            auto_theme_event(hwnd,crate::features::auto_theme::tray::Event::Boundary);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_TRAY_RETRY => {
            retry_classic_tray_icon(hwnd);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_IDLE_TRIM => {
            let _ = KillTimer(hwnd, TIMER_IDLE_TRIM);
            #[cfg(feature = "ui-winui")]
            if REACTOR_TRAY_ACTIVE.load(Ordering::Relaxed) && win32::is_active_console_session() {
                spawn_tooltip_refresh_throttled(false);
            }
            std::thread::spawn(win32::trim_idle_memory);
            LRESULT(0)
        }
        #[cfg(feature = "ui-winui")]
        WM_TIMER if wparam.0 == TIMER_TOOLTIP => {
            if REACTOR_TRAY_ACTIVE.load(Ordering::Relaxed) && win32::is_active_console_session() {
                if is_cursor_near_taskbar() {
                    spawn_tooltip_refresh_throttled(false);
                } else if !crate::features::app_profiles::is_game_session_active() {
                    let plugged = power_coord().0.lock().ok().and_then(|st| st.last_observed);
                    let idle_ms = if plugged.unwrap_or(true) {
                        TOOLTIP_IDLE_AC_MS
                    } else {
                        TOOLTIP_IDLE_DC_MS
                    };
                    let stale = LAST_TIP_POLL
                        .lock()
                        .ok()
                        .map(|g| {
                            g.is_none_or(|t| {
                                t.elapsed() >= std::time::Duration::from_millis(idle_ms)
                            })
                        })
                        .unwrap_or(true);
                    if stale {
                        spawn_tooltip_refresh_throttled(false);
                    }
                }
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_SCHEDULE => {
            TIMER_SCHEDULE_TARGET_MS.store(0, Ordering::Relaxed);
            unsafe {
                let _ = KillTimer(hwnd, TIMER_SCHEDULE);
            }
            if schedule::is_enabled() {
                let pair = bg_worker();
                match pair.0.lock() {
                    Ok(mut g) => g.schedule_due = true,
                    Err(poisoned) => poisoned.into_inner().schedule_due = true,
                }
                pair.1.notify_one();
            }
            sync_timers(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            #[cfg(feature="auto-theme-p5")]
            auto_theme_event(hwnd,crate::features::auto_theme::tray::Event::Exit);
            if !REACTOR_TRAY_ACTIVE.load(Ordering::Relaxed) {
                remove_tray_icon(hwnd);
            }
            for pn in POWER_NOTIFIES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .drain(..)
            {
                let _ = UnregisterPowerSettingNotification(HPOWERNOTIFY(pn));
            }
            let wts_raw = WTS_MODULE_HANDLE.swap(0, Ordering::SeqCst);
            if wts_raw != 0 {
                let hmod = windows::Win32::Foundation::HMODULE(wts_raw as *mut _);
                if let Some(p) = unsafe {
                    windows::Win32::System::LibraryLoader::GetProcAddress(
                        hmod,
                        windows::core::s!("WTSUnRegisterSessionNotification"),
                    )
                } {
                    type WtsUnregFn = unsafe extern "system" fn(HWND) -> i32;
                    let unreg: WtsUnregFn = unsafe { std::mem::transmute(p) };
                    unsafe {
                        let _ = unreg(hwnd);
                    }
                }
                let _ = unsafe { windows::Win32::Foundation::FreeLibrary(hmod) };
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_restart_waits_before_launch_and_recovers_after_confirmed_exit() {
        use std::cell::Cell;
        use win32::{TrayRestartAttempt::*, TrayRestartLaunchError::Failed};
        let predecessor_exited = Cell::new(false);
        let mut attempts = Vec::new();
        let result = run_tray_restart_attempts(
            Replace,
            || {
                predecessor_exited.set(true);
                Ok(())
            },
            |attempt| {
                assert!(predecessor_exited.get());
                attempts.push(attempt);
                match attempt {
                    Replace => Err(Failed(std::io::Error::other(
                        "replacement exited before ready",
                    ))),
                    Recover => Ok(()),
                    Start => panic!("handoff must preserve restart mode"),
                }
            },
        );
        assert_eq!(result.unwrap(), Recover);
        assert_eq!(attempts, [Replace, Recover]);
    }

    #[test]
    fn tray_restart_never_launches_when_predecessor_exit_is_unconfirmed() {
        use std::io::{Error, ErrorKind};
        let result = run_tray_restart_attempts(
            win32::TrayRestartAttempt::Replace,
            || Err(Error::new(ErrorKind::Interrupted, "handoff cancelled")),
            |_| panic!("predecessor may still be running"),
        );
        assert_eq!(result.unwrap_err().kind(), ErrorKind::Interrupted);
    }

    #[test]
    fn tray_restart_never_retries_an_unconfirmed_replacement() {
        use win32::{TrayRestartAttempt::*, TrayRestartLaunchError::Unconfirmed};
        let result = run_tray_restart_attempts(
            Replace,
            || Ok(()),
            |attempt| {
                assert_eq!(attempt, Replace);
                Err(Unconfirmed(std::io::Error::other(
                    "replacement may still be running",
                )))
            },
        );
        assert!(result.is_err());
    }

    #[test]
    fn tray_restart_reports_only_ready_attempts_and_retries_at_most_once() {
        use win32::{TrayRestartAttempt::*, TrayRestartLaunchError::Failed};
        assert_eq!(
            run_tray_restart_attempts(
                Start,
                || Ok(()),
                |attempt| {
                    assert_eq!(attempt, Start);
                    Ok(())
                }
            )
            .unwrap(),
            Start
        );

        let mut attempts = Vec::new();
        let result = run_tray_restart_attempts(
            Replace,
            || Ok(()),
            |attempt| {
                attempts.push(attempt);
                Err(Failed(std::io::Error::other("icon registration failed")))
            },
        );
        assert!(result.is_err());
        assert_eq!(attempts, [Replace, Recover]);
    }

    #[test]
    fn resume_and_acdc_coalescing() {
        use std::cell::Cell;

        for (initial, resume_first) in [(true, false), (true, true), (false, false), (false, true)]
        {
            let mut state = PowerCoordState::default();
            state.initialize(initial);
            state.pending_resume = resume_first;
            assert!(state.observe(!initial));
            assert!(!state.observe(!initial));
            state.pending_resume = true;
            assert_eq!(state.last_applied, Some(initial));

            let batch = state.take_batch().unwrap();
            let coord = Mutex::new(state);
            let source = Cell::new(initial);
            let mut transitions = Vec::new();
            assert!(batch.run(
                &coord,
                |resume| {
                    assert!(resume);
                    source.set(!initial);
                },
                || source.get(),
                |plugged| {
                    assert_eq!(coord.lock().unwrap().last_applied, Some(initial));
                    transitions.push(plugged);
                },
                |_| panic!("coalesced transition was lost"),
            ));
            assert_eq!(transitions, [!initial]);
            let mut state = coord.into_inner().unwrap();
            assert_eq!(state.last_applied, Some(!initial));
            assert!(state.take_batch().is_none());
        }

        let mut state = PowerCoordState::default();
        state.initialize(true);
        state.pending_resume = true;
        let batch = state.take_batch().unwrap();
        let coord = Mutex::new(state);
        let mut transitions = Vec::new();
        assert!(batch.run(
            &coord,
            |resume| assert!(resume),
            || false, // Unplug during sleep, without an AC/DC notification.
            |plugged| {
                transitions.push(plugged);
                assert!(coord.lock().unwrap().observe(true)); // Replug during dispatch.
            },
            |_| panic!("resume must resample AC/DC"),
        ));
        let batch = {
            let mut state = coord.lock().unwrap();
            assert_eq!(
                (state.last_applied, state.last_observed),
                (Some(false), Some(true))
            );
            state.take_batch().unwrap()
        };
        assert!(batch.run(
            &coord,
            |resume| assert!(!resume),
            || true,
            |plugged| transitions.push(plugged),
            |_| panic!("unexpected second resume"),
        ));
        assert_eq!(transitions, [false, true]);
        assert!(coord.lock().unwrap().take_batch().is_none());

        // A transient notification that settles back to AC causes no writes.
        assert!(coord.lock().unwrap().observe(false));
        let batch = coord.lock().unwrap().take_batch().unwrap();
        assert!(!batch.run(
            &coord,
            |resume| assert!(!resume),
            || true,
            |_| panic!("stale target applied"),
            |_| panic!("unexpected resume"),
        ));
        assert_eq!(coord.lock().unwrap().last_observed, Some(true));
        coord.lock().unwrap().pending_resume = true;
        let batch = coord.lock().unwrap().take_batch().unwrap();
        let mut resumed = None;
        assert!(batch.run(
            &coord,
            |resume| assert!(resume),
            || true,
            |_| panic!("unchanged resume must not duplicate a transition"),
            |plugged| resumed = Some(plugged),
        ));
        assert_eq!(resumed, Some(true));
    }

    #[test]
    fn tray_refresh_coalesces_hover_but_rechecks_after_a_command() {
        let mut queue = RefreshQueue::default();
        assert!(queue.request(false));
        assert!(!queue.request(false));
        assert!(!queue.finish());
        assert!(queue.request(true));
        assert!(!queue.request(true));
        assert!(!queue.request(true));
        assert!(!queue.request(false));
        assert!(queue.finish());
        assert!(!queue.finish());
        assert!(queue.request(false));
    }

    #[test]
    fn middle_trim_only_fires_on_enabled_button_release() {
        assert!(!middle_click_should_trim(WM_MBUTTONUP, false));
        assert!(middle_click_should_trim(WM_MBUTTONUP, true));
        assert!(!middle_click_should_trim(WM_LBUTTONUP, true));
        assert!(!middle_click_should_trim(WM_RBUTTONUP, true));
        assert!(!middle_click_should_trim(WM_MBUTTONUP - 1, true));
    }

    #[test]
    fn tray_trim_guard_rejects_overlapping_requests_and_recovers() {
        let busy = AtomicBool::new(false);
        let guard = TrayTrimGuard::acquire(&busy).unwrap();
        assert!(TrayTrimGuard::acquire(&busy).is_none());
        drop(guard);
        assert!(TrayTrimGuard::acquire(&busy).is_some());
    }

    #[test]
    fn tooltip_copy_preserves_utf16_boundaries_and_terminator() {
        let tip = format!("{}😀", "a".repeat(126));
        let wide = copy_tooltip_wide(&tip);
        assert_eq!(wide[126], 0);
        assert_eq!(wide[127], 0);
        assert_eq!(String::from_utf16(&wide[..126]).unwrap(), "a".repeat(126));
    }

    #[test]
    fn ensure_icon_bytes_repairs_missing_and_corrupted_files() {
        let dir = std::env::temp_dir().join(format!("md_icon_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("magicdeck.ico");
        assert!(ensure_icon_bytes_at(&path));
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            ICON_BYTES.len() as u64
        );

        // Truncated or same-length corrupted icon must be rewritten so Reactor NotifyIcon::build never panics.
        std::fs::write(&path, b"").unwrap();
        assert!(ensure_icon_bytes_at(&path));
        assert_eq!(std::fs::read(&path).unwrap(), ICON_BYTES);

        let corrupted = vec![0xAAu8; ICON_BYTES.len()];
        std::fs::write(&path, &corrupted).unwrap();
        assert!(ensure_icon_bytes_at(&path));
        assert_eq!(std::fs::read(&path).unwrap(), ICON_BYTES);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "ui-winui")]
    #[test]
    fn point_near_rect_honors_margin_and_extremes() {
        use windows::Win32::Foundation::{POINT, RECT};
        let rc = RECT {
            left: 0,
            top: 1032,
            right: 1920,
            bottom: 1080,
        };
        assert!(point_near_rect(POINT { x: 1850, y: 1050 }, rc, 48));
        assert!(point_near_rect(POINT { x: 1850, y: 984 }, rc, 48));
        assert!(!point_near_rect(POINT { x: 1850, y: 983 }, rc, 48));
        assert!(!point_near_rect(POINT { x: 500, y: 500 }, rc, 48));
        let extreme = RECT {
            left: i32::MIN,
            top: i32::MIN,
            right: i32::MAX,
            bottom: i32::MAX,
        };
        assert!(point_near_rect(POINT { x: 0, y: 0 }, extreme, 48));
    }

    #[test]
    fn diagnostics_report_includes_key_sections_and_omits_serial_numbers() {
        let report = build_diagnostics();
        assert!(report.contains("MagicDeck v"));
        assert!(report.contains("Laptop:"));
        assert!(report.contains("CPU:"));
        assert!(report.contains("Power:"));
        assert!(report.contains("Performance:"));
        let lower = report.to_ascii_lowercase();
        assert!(!lower.contains("serialnumber"));
        assert!(!lower.contains("serial number:"));
    }
}
