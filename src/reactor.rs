use crate::features::{
    charge_limit, devices, display, hotkeys, keep_awake, memory_trim, schedule, touchpad,
};
use crate::hardware::privileged;
use crate::i18n::{t, tf};
use crate::maintenance::{autostart, installer};
use crate::native::{registry, win32};
use crate::state::collect_snapshot;
use crate::ui::main_window::{MainInput, MainWindow};
use crate::ui::osd_window;
use crate::ui::setup_window::{SetupInput, SetupMode, SetupWindow};
use crate::ui::tray_menu;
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
    SetTimer, SMTO_ABORTIFHUNG, SMTO_ERRORONEXIT,
    TranslateMessage, HICON, IMAGE_ICON, LR_LOADFROMFILE, MSG, MSGFLT_ALLOW, SM_CXSMICON,
    SM_CYSMICON, WM_CONTEXTMENU, WM_COPYDATA, WM_DESTROY, WM_LBUTTONUP, WM_MBUTTONUP, WM_MOUSEMOVE,
    WM_POWERBROADCAST, WM_RBUTTONUP, WM_SETTINGCHANGE, WM_TIMER, WM_USER, WNDCLASSW,
    WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows_reactor::*;

const WM_APP_TRAY: u32 = WM_USER + 1;
const WM_APP_SHOW_MAIN: u32 = WM_USER + 10;
const WM_APP_REFRESH: u32 = WM_USER + 11;
const WM_APP_SHOW_OSD: u32 = WM_USER + 13;
const WM_APP_QUIT: u32 = WM_USER + 14;
const WM_APP_TOOLTIP: u32 = WM_USER + 15;
const WM_APP_BLACK_CURTAIN: u32 = WM_USER + 16;
const WM_APP_UI_SHOW: u32 = WM_USER + 17;
const WM_APP_UI_REFRESH: u32 = WM_USER + 18;

const TIMER_SCHEDULE: usize = 1;
const TIMER_IDLE_TRIM: usize = 2;
const TIMER_TRAY_RETRY: usize = 3;
const TRAY_ICON_ID: u32 = 1;
const COPYDATA_OSD_MAGIC: usize = 0x4D44_4F53;

static WINDOW_ONLY_MODE: AtomicBool = AtomicBool::new(false);
static TRAY_MODE: AtomicBool = AtomicBool::new(false);
static MSG_HWND: AtomicIsize = AtomicIsize::new(0);
static UI_HWND: AtomicIsize = AtomicIsize::new(0);
static TASKBAR_CREATED_MSG: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static TRAY_ICON_HANDLE: AtomicIsize = AtomicIsize::new(0);
static WTS_MODULE_HANDLE: AtomicIsize = AtomicIsize::new(0);
static MENU_OPEN: AtomicBool = AtomicBool::new(false);
static TRAY_TRIM_BUSY: AtomicBool = AtomicBool::new(false);
const TRAY_MIDDLE_TRIM_KEY: &str = "App.TrayMiddleClickTrim";

static LAST_PLUGGED: Mutex<Option<bool>> = Mutex::new(None);
static LOW_BATT_NOTIFIED: Mutex<bool> = Mutex::new(false);
static FULL_BATT_NOTIFIED: Mutex<bool> = Mutex::new(false);
static POWER_NOTIFIES: Mutex<Vec<isize>> = Mutex::new(Vec::new());
static TRAY_EVENTS: Mutex<Option<win32::NamedEventGroup>> = Mutex::new(None);
static UI_EVENTS: Mutex<Option<win32::NamedEventGroup>> = Mutex::new(None);
static PENDING_TOOLTIP: Mutex<Option<String>> = Mutex::new(None);
static LAST_TOOLTIP_TEXT: Mutex<Option<String>> = Mutex::new(None);
static LAST_TIP_POLL: Mutex<Option<std::time::Instant>> = Mutex::new(None);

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
            let setup_mode = if installer::is_installed() {
                SetupMode::Update
            } else {
                SetupMode::Install
            };
            if let Err(e) = App::run_application::<SetupOnlyApp>(setup_mode) {
                eprintln!("MagicDeck setup windows-reactor error: {e}");
            }
        }
        LaunchMode::Window(page) => {
            WINDOW_ONLY_MODE.store(true, Ordering::SeqCst);
            if let Err(e) = App::run_application::<WindowOnlyApp>(page) {
                crate::maintenance::logger::error(&format!("windows-reactor UI error: {e}"));
                eprintln!("MagicDeck windows-reactor error: {e}");
            }
        }
        LaunchMode::Tray => {
            TRAY_MODE.store(true, Ordering::SeqCst);
            apply_early_boot_hardware_defaults();
            run_tray_daemon();
        }
    }
}


#[derive(Clone, Debug)]
enum SetupOnlyMsg {
    Exit,
}

/// Standalone installer/updater host: never runs background watchers or tray icon.
struct SetupOnlyApp {
    mode: SetupMode,
    icon_path: PathBuf,
    logo_path: PathBuf,
}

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

#[derive(Clone, Debug)]
enum WindowMsg {
    Show(Option<String>),
    RefreshFromTray,
    NotifyTrayRefresh,
    OpenUninstall,
    Exit,
}

thread_local! {
    static UI_SENDER: RefCell<Option<LocalSender<WindowMsg>>> = const { RefCell::new(None) };
}

fn send_ui(msg: WindowMsg) {
    UI_SENDER.with(|s| {
        if let Some(tx) = s.borrow().as_ref() {
            let _ = tx.send(msg);
        }
    });
}

/// On-demand WinUI 3 host (`MagicDeck.exe --window`). Exits completely when closed so
/// WinUI 3 / XAML / DXGI memory returns 100% to Windows while `--tray` stays lean.
struct WindowOnlyApp {
    icon_path: PathBuf,
    logo_path: PathBuf,
    start_page: Option<String>,
    nav_seq: u64,
    refresh_seq: u64,
}

impl Application for WindowOnlyApp {
    type Input = Option<String>;
    type Message = WindowMsg;

    fn create(page: &Option<String>, ctx: &ApplicationContext<Self>) -> Self {
        UI_SENDER.with(|s| *s.borrow_mut() = Some(ctx.sender()));
        let icon_path = ensure_tray_icon_file();
        let logo_path = ensure_app_logo_file(&icon_path);
        win32::set_efficiency_mode(false);
        init_ui_ipc_bridge();
        let initial = page.clone().or_else(|| {
            let p = registry::read_hkcu_string(registry::H_SUPER_KEY, "App.PendingPage");
            let _ = registry::write_hkcu_string(registry::H_SUPER_KEY, "App.PendingPage", None);
            p
        });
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
                let _ =
                    PostMessageW(HWND(hwnd_raw as *mut _), WM_APP_UI_SHOW, WPARAM(0), LPARAM(0));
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
                let _ = PostMessageW(HWND(hwnd_raw as *mut _), WM_APP_QUIT, WPARAM(0), LPARAM(0));
            }),
        ),
    ]);
    if let Ok(mut slot) = UI_EVENTS.lock() {
        *slot = group;
    }
}

unsafe extern "system" fn ui_bridge_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_APP_UI_SHOW => {
            let pending = registry::read_hkcu_string(registry::H_SUPER_KEY, "App.PendingPage");
            let _ = registry::write_hkcu_string(registry::H_SUPER_KEY, "App.PendingPage", None);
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
        send_ui(WindowMsg::RefreshFromTray);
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
    let ui_h = UI_HWND.load(Ordering::SeqCst);
    if ui_h != 0 {
        unsafe {
            let _ = PostMessageW(HWND(ui_h as *mut _), WM_APP_SHOW_OSD, WPARAM(0), LPARAM(0));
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

    if let Some(p) = page {
        let _ = registry::write_hkcu_string(registry::H_SUPER_KEY, "App.PendingPage", Some(p));
    } else {
        let _ = registry::write_hkcu_string(registry::H_SUPER_KEY, "App.PendingPage", None);
    }
    if running {
        let _ = win32::signal_show_event("Local\\MagicDeckUiShow");
        return;
    }
    let arg = match page {
        Some(p) => format!("--window {p}"),
        None => "--window".to_string(),
    };
    let _ = win32::spawn_self(&arg);
}

fn sync_watchers() {
    touchpad::sync_event_listeners();
    crate::features::app_profiles::sync_watcher();
    crate::features::popup_blocker::sync_watcher();
    hotkeys::sync_bios_key_listener();
}

fn stop_watchers() {
    if let Ok(mut slot) = TRAY_EVENTS.lock() {
        slot.take();
    }
    touchpad::stop_event_listeners();
    crate::features::app_profiles::stop_watcher();
    crate::features::popup_blocker::stop_watcher();
    crate::features::app_profiles::restore_baseline_if_active();
    crate::features::game_tuning::cleanup_all();
    crate::ui::game_hud::shutdown();
    hotkeys::stop_bios_key_listener(Some(std::time::Duration::from_millis(250)));
    crate::features::gpu_oc::unload_nvapi();
}

fn run_tray_daemon() {
    win32::opt_out_thread_efficiency_mode(false);
    let icon_path = ensure_tray_icon_file();
    init_tray_window(&icon_path);
    std::thread::spawn(|| {
        if !win32::is_elevated() {
            touchpad::reapply();
        }
        touchpad::sync_event_listeners();
    });
    win32::set_efficiency_mode(true);

    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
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

fn add_tray_icon(hwnd: HWND) {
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
            let _ = SetTimer(hwnd, TIMER_TRAY_RETRY, 1000, None);
            return;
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
    } else if eq("popup_toggle") {
        if crate::features::popup_blocker::toggle_master_enabled().is_ok() {
            crate::features::popup_blocker::sync_watcher();
            tray_menu::mark_dirty();
        }
    } else if eq("popup_pause") {
        if crate::features::popup_blocker::toggle_pause_one_hour().is_ok() {
            crate::features::popup_blocker::sync_watcher();
            tray_menu::mark_dirty();
        }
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
    } else if eq("chg_home") {
        std::thread::spawn(|| {
            if privileged::run_action("charge-limit", "Home", true).is_ok() {
                charge_limit::save_chosen("Home");
            }
            notify_refresh();
        });
    } else if eq("chg_office") {
        std::thread::spawn(|| {
            if privileged::run_action("charge-limit", "Office", true).is_ok() {
                charge_limit::save_chosen("Office");
            }
            notify_refresh();
        });
    } else if eq("chg_travel") {
        std::thread::spawn(|| {
            if privileged::run_action("charge-limit", "Travel", true).is_ok() {
                charge_limit::save_chosen("Travel");
            }
            notify_refresh();
        });
    } else if eq("chg_custom") {
        std::thread::spawn(|| {
            let (s, e) = charge_limit::saved_custom_range();
            let arg = format!("Custom:{s}-{e}");
            let ok = if win32::is_elevated() {
                charge_limit::apply_custom_range(s, e).is_ok()
            } else {
                privileged::run_action("charge-limit", &arg, true).is_ok()
            };
            if ok {
                charge_limit::save_chosen(&arg);
            }
            notify_refresh();
        });
    } else if eq("chg_off") {
        std::thread::spawn(|| {
            if privileged::run_action("charge-limit", "Off", true).is_ok() {
                charge_limit::save_chosen("Off");
            }
            notify_refresh();
        });
    } else if eq("chg_once") {
        let cur =
            registry::read_hkcu_flag(registry::H_SUPER_KEY, "Charge.Once").unwrap_or(false);
        std::thread::spawn(move || {
            let pl = win32::get_power_state().plugged_in;
            let _ = charge_limit::set_charge_once(!cur, pl);
            notify_refresh();
        });
    } else if eq("kb_off") {
        let _ = privileged::run_action("keyboard-light", "Off", true);
    } else if eq("kb_dim") {
        let _ = privileged::run_action("keyboard-light", "Dim", true);
    } else if eq("kb_bright") {
        let _ = privileged::run_action("keyboard-light", "Bright", true);
    } else if eq("kb_auto") {
        let _ = privileged::run_action("keyboard-light", "Auto", true);
    } else if eq("kb_idle_0") {
        let _ = privileged::run_action("keyboard-light-timeout", "0", true);
    } else if eq("kb_idle_15") {
        let _ = privileged::run_action("keyboard-light-timeout", "15", true);
    } else if eq("kb_idle_30") {
        let _ = privileged::run_action("keyboard-light-timeout", "30", true);
    } else if eq("kb_idle_60") {
        let _ = privileged::run_action("keyboard-light-timeout", "60", true);
    } else if eq("kb_idle_300") {
        let _ = privileged::run_action("keyboard-light-timeout", "300", true);
    } else if eq("fn_std") {
        let _ = privileged::run_action("fn-mode", "Standard", true);
    } else if eq("fn_media") {
        let _ = privileged::run_action("fn-mode", "Media", true);
    } else if eq("snd_spatial") {
        let _ = privileged::run_action("spatial-audio", "true", true);
    } else if eq("snd_stereo") {
        let _ = privileged::run_action("spatial-audio", "false", true);
    } else if let Some(hz_str) = cmd.strip_prefix("disp_hz_") {
        if let Ok(hz) = hz_str.parse::<u32>() {
            std::thread::spawn(move || {
                let _ = display::set_auto_rate(false);
                let _ = display::set_refresh_rate(hz);
                notify_refresh();
            });
        }
        return;
    } else if eq("disp_auto") {
        std::thread::spawn(|| {
            let _ = display::set_auto_rate(true);
            notify_refresh();
        });
        return;
    } else if eq("disp_curtain") {
        display::toggle_black_curtain();
    } else if eq("disp_ext") {
        let next = !display::is_external_only_active();
        let _ = display::set_external_only(next);
    } else if eq("shadow_off") {
        let _ = display::set_shadow_boost("off");
    } else if eq("shadow_soft") {
        let _ = display::set_shadow_boost("soft");
    } else if eq("shadow_strong") {
        let _ = display::set_shadow_boost("strong");
    } else if eq("turbo_full") {
        let _ = crate::features::power_tuning::set_turbo_mode("full");
    } else if eq("turbo_gaming") {
        let _ = crate::features::power_tuning::set_turbo_mode("gaming");
    } else if eq("turbo_eff") {
        let _ = crate::features::power_tuning::set_turbo_mode("efficient");
    } else if eq("turbo_off") {
        let _ = crate::features::power_tuning::set_turbo_mode("off");
    } else if eq("col_native") {
        let _ = display::set_color_mode("Native");
    } else if eq("col_srgb") {
        let _ = display::set_color_mode("sRGB");
    } else if eq("col_p3") {
        let _ = display::set_color_mode("DisplayP3");
    } else if eq("col_adobe") {
        let _ = display::set_color_mode("AdobeRGB");
    } else if eq("col_white") {
        let cur = registry::read_hkcu_flag(registry::H_SUPER_KEY, "Color.NativeWhite")
            .unwrap_or(false);
        let _ = display::set_native_white(!cur);
    } else if eq("perf_smart") {
        std::thread::spawn(|| {
            if privileged::run_action("performance-mode", "Smart", true).is_ok() {
                hotkeys::show_perf_osd("Smart");
            }
            notify_refresh();
        });
    } else if eq("perf_perf") {
        std::thread::spawn(|| {
            if privileged::run_action("performance-mode", "Performance", true).is_ok() {
                hotkeys::show_perf_osd("Performance");
            }
            notify_refresh();
        });
    } else if eq("perf_hunter") {
        std::thread::spawn(|| {
            if privileged::run_action("performance-mode", "Hunter", true).is_ok() {
                hotkeys::show_perf_osd("Hunter");
            }
            notify_refresh();
        });
    } else if let Some(g_str) = cmd.strip_prefix("perf_gear_") {
        if let Ok(g) = g_str.parse::<u8>() {
            std::thread::spawn(move || {
                if privileged::run_action("hunter-gear", &g.to_string(), true).is_ok() {
                    hotkeys::show_perf_osd("Hunter");
                }
                notify_refresh();
            });
        }
    } else if eq("win_eff") {
        let _ = win32::set_power_overlay_mode("Efficiency");
    } else if eq("win_bal") {
        let _ = win32::set_power_overlay_mode("Balanced");
    } else if eq("win_perf") {
        let _ = win32::set_power_overlay_mode("Performance");
    } else if let Some(gpu_mode) = match cmd {
        "gpu_hybrid" => Some("Hybrid"),
        "gpu_smart" => Some("Smart"),
        "gpu_integrated" => Some("Integrated"),
        "gpu_discrete" => Some("Discrete"),
        _ => None,
    } {
        std::thread::spawn(move || {
            let res = if win32::is_elevated() {
                crate::features::gpu_mux::apply_mode(gpu_mode)
            } else {
                privileged::run_action("gpu-mode", gpu_mode, true)
                    .map(|_| gpu_mode == "Discrete")
            };
            if let Ok(needs_reboot) = res {
                if needs_reboot {
                    osd_window::post_popup(
                        osd_window::PopupIcon::Info,
                        t("Graphics"),
                        Some(t("Restart your laptop to apply the graphics mode.")),
                        None,
                    );
                }
            }
            notify_refresh();
        });
    } else if eq("fan_turbo") {
        let next = !crate::features::cooling::read_state().fan_full;
        std::thread::spawn(move || {
            let res = privileged::run_action(
                "fan-full",
                if next { "true" } else { "false" },
                true,
            );
            if res.is_ok() {
                osd_window::post_popup(
                    osd_window::PopupIcon::Info,
                    t(if next { "Turbo fan on" } else { "Turbo fan off" }),
                    None,
                    None,
                );
            }
            notify_refresh();
        });
    } else if eq("touch_toggle") {
        let off = devices::is_touchscreen_disabled().unwrap_or(false);
        let _ = privileged::run_action(
            "touchscreen-off",
            if !off { "true" } else { "false" },
            true,
        );
    } else if eq("tp_soft") {
        let _ = touchpad::set_vibration("Soft");
    } else if eq("tp_med") {
        let _ = touchpad::set_vibration("Medium");
    } else if eq("tp_strong") {
        let _ = touchpad::set_vibration("Strong");
    } else if eq("startup") {
        std::thread::spawn(|| {
            let next = !autostart::is_enabled();
            if let Err(err) = privileged::run_action("startup-enabled", if next { "true" } else { "false" }, true) {
                osd_window::post_popup(osd_window::PopupIcon::Warning, "开机自启设置失败", Some(err), None);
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

fn ensure_tray_icon_file() -> PathBuf {
    let dir = std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir())
        .join("MagicDeck");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("magicdeck.ico");
    if !path.exists() {
        let _ = std::fs::write(&path, ICON_BYTES);
    }
    path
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
                let (run_tooltip, run_schedule) = {
                    let (lock, cv) = &*worker_pair;
                    let mut guard = match lock.lock() {
                        Ok(g) => g,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    while !guard.tooltip_queue.running && !guard.schedule_due {
                        guard = match cv.wait(guard) {
                            Ok(g) => g,
                            Err(poisoned) => poisoned.into_inner(),
                        };
                    }
                    let rt = guard.tooltip_queue.running;
                    let rs = std::mem::take(&mut guard.schedule_due);
                    (rt, rs)
                };

                if run_tooltip {
                    loop {
                        let sample = crate::hardware::sensors::read_all();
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
                        tray_menu::refresh_entries(&sample);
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

fn spawn_tooltip_refresh_throttled(force: bool) {
    if !force {
        let min_gap_ms = if tray_menu::is_dirty() { 300 } else { 1500 };
        let Ok(mut last) = LAST_TIP_POLL.lock() else {
            return;
        };
        if last.is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(min_gap_ms)) {
            return;
        }
        *last = Some(std::time::Instant::now());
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
fn reconcile_startup_osd(hardware_ready: std::sync::mpsc::Receiver<()>) {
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
        if (before.osd_running || before.controller_running)
            && win32::get_power_state().plugged_in
        {
            let _ = crate::features::performance_mode::restore_ac_preference_on_boot_or_resume();
        }
        if attempts == 2 {
            break;
        }
    }
}

/// Short-lived elevated startup helper (`MagicDeck.exe --apply-startup`).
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

    let (hardware_ready, ready) = std::sync::mpsc::channel();
    let oem_thread = (crate::features::pc_manager_compat::read_mode() == "full")
        .then(|| std::thread::spawn(move || reconcile_startup_osd(ready)));

    if !registry::read_hkcu_flag(registry::H_SUPER_KEY, "Charge.Once").unwrap_or(false) {
        if let Some(chosen) = registry::read_hkcu_string(registry::H_SUPER_KEY, "Charge.Chosen") {
            let _ = charge_limit::apply_preset(&chosen);
        }
    }
    if initial_plugged {
        let _ = crate::features::performance_mode::restore_ac_preference_on_boot_or_resume();
    } else {
        let _ = crate::features::performance_mode::sync_from_bios();
    }

    let _ = crate::features::power_tuning::apply_refresh_for_power_source(initial_plugged);
    crate::features::power_tuning::handle_power_source_change(initial_plugged);

    crate::features::cooling::apply_startup();
    crate::features::gpu_oc::apply_startup();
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

fn spawn_apply_startup_helper() {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let Ok(exe) = std::env::current_exe() else {
        crate::maintenance::logger::warn("Failed to locate current exe for --apply-startup");
        return;
    };
    let child = std::process::Command::new(exe)
        .arg("--apply-startup")
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
    let mut child = match child {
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
    std::thread::Builder::new()
        .name("md-startup-wait".into())
        .spawn(move || {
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
                        crate::maintenance::logger::warn(&format!(
                            "--apply-startup wait error: {e}"
                        ));
                        break;
                    }
                }
            }
            sync_watchers();
            notify_refresh();
            win32::trim_idle_memory();
        })
        .ok();
}

fn apply_early_boot_hardware_defaults() {
    let seen = registry::read_hkcu_flag(registry::H_SUPER_KEY, "App.FirstRunDone")
        .unwrap_or(false);
    if !seen {
        let _ = registry::write_hkcu_flag(registry::H_SUPER_KEY, "App.FirstRunDone", Some(true));
        if registry::read_hkcu_string(registry::H_SUPER_KEY, "Charge.Chosen").is_none() {
            charge_limit::save_chosen("Home");
        }
    }
    let initial_plugged = win32::get_power_state().plugged_in;
    *LAST_PLUGGED.lock().unwrap() = Some(initial_plugged);
    if win32::is_elevated() {
        spawn_apply_startup_helper();
    }
}

fn init_tray_window(icon_path: &Path) {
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

    let hicon = load_small_tray_icon(icon_path);
    TRAY_ICON_HANDLE.store(hicon.0 as isize, Ordering::SeqCst);
    add_tray_icon(hwnd);
    tray_menu::mark_dirty();

    unsafe {
        let mut notifies = POWER_NOTIFIES.lock().unwrap();
        for guid in [
            windows::core::GUID::from_u128(0x5d3e9a59_e9d5_4b00_a6bd_ff34ff516548), // GUID_ACDC_POWER_SOURCE
            windows::core::GUID::from_u128(0x245d8541_3943_4422_b025_13a784f679b7), // GUID_POWERSCHEME_PERSONALITY
            windows::core::GUID::from_u128(0xe00958c0_c213_4ace_ac77_fecced20ee20), // GUID_POWER_SAVING_STATUS
            windows::core::GUID::from_u128(0xa7ad8041_b45a_4cae_87a3_eecbb468a9e1), // GUID_BATTERY_PERCENTAGE_REMAINING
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
                let _ =
                    PostMessageW(HWND(hwnd_raw as *mut _), WM_APP_SHOW_MAIN, WPARAM(0), LPARAM(0));
            }),
        ),
        (
            "Local\\MagicDeckRefresh",
            Box::new(move || unsafe {
                let _ = PostMessageW(
                    HWND(hwnd_raw as *mut _),
                    WM_APP_REFRESH,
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
            "Local\\MagicDeckQuit",
            Box::new(move || unsafe {
                let _ = PostMessageW(HWND(hwnd_raw as *mut _), WM_APP_QUIT, WPARAM(0), LPARAM(0));
            }),
        ),
    ]);
    if let Ok(mut slot) = TRAY_EVENTS.lock() {
        *slot = group;
    }

    hotkeys::register_open_main(move || unsafe {
        let _ = PostMessageW(HWND(hwnd_raw as *mut _), WM_APP_SHOW_MAIN, WPARAM(0), LPARAM(0));
    });
    hotkeys::start_bios_key_listener(move || unsafe {
        let _ = PostMessageW(HWND(hwnd_raw as *mut _), WM_APP_REFRESH, WPARAM(0), LPARAM(0));
    });
    if crate::features::app_profiles::is_enabled() {
        crate::features::app_profiles::start_watcher();
    }
    if crate::features::popup_blocker::should_run_watcher() {
        crate::features::popup_blocker::start_watcher();
    }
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
            let _ = SetTimer(hwnd, TIMER_SCHEDULE, ms, None);
        } else {
            let _ = KillTimer(hwnd, TIMER_SCHEDULE);
        }
    }
}

fn fast_exit_tray(hwnd: HWND) {
    crate::maintenance::logger::info("Exiting MagicDeck tray daemon");
    stop_watchers();
    let h = MSG_HWND.swap(0, Ordering::SeqCst);
    let target = if !hwnd.0.is_null() {
        hwnd
    } else {
        HWND(h as *mut _)
    };
    if !target.0.is_null() {
        crate::ui::game_hud::unregister_hotkey(target);
        remove_tray_icon(target);
        unsafe {
            let _ = KillTimer(target, TIMER_SCHEDULE);
            let _ = KillTimer(target, TIMER_IDLE_TRIM);
            let _ = KillTimer(target, TIMER_TRAY_RETRY);
            let _ = DestroyWindow(target);
        }
    }
    let icon_raw = TRAY_ICON_HANDLE.swap(0, Ordering::SeqCst);
    if icon_raw != 0 {
        unsafe {
            let _ = DestroyIcon(HICON(icon_raw as *mut _));
        }
    }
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
        *LOW_BATT_NOTIFIED.lock().unwrap() = false;
        let charge_once =
            registry::read_hkcu_flag(registry::H_SUPER_KEY, "Charge.Once").unwrap_or(false);
        if charge_once && pct >= 100 {
            let mut full_flag = FULL_BATT_NOTIFIED.lock().unwrap();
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
            *FULL_BATT_NOTIFIED.lock().unwrap() = false;
        }
    } else {
        *FULL_BATT_NOTIFIED.lock().unwrap() = false;
        if pct <= 20 {
            let mut low_flag = LOW_BATT_NOTIFIED.lock().unwrap();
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
            *LOW_BATT_NOTIFIED.lock().unwrap() = false;
        }
    }
}

fn on_system_resume() {
    if !win32::is_active_console_session() {
        return;
    }
    static LAST_RESUME: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    {
        let mut g = LAST_RESUME.lock().unwrap();
        if g.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(5)) {
            return;
        }
        *g = Some(std::time::Instant::now());
    }
    crate::maintenance::logger::info("System resumed from sleep; restoring saved hardware settings");
    std::thread::spawn(|| {
        win32::opt_out_thread_efficiency_mode(true);
        std::thread::sleep(std::time::Duration::from_millis(1500));
        if win32::is_elevated() {
            if !registry::read_hkcu_flag(registry::H_SUPER_KEY, "Charge.Once").unwrap_or(false) {
                if let Some(chosen) =
                    registry::read_hkcu_string(registry::H_SUPER_KEY, "Charge.Chosen")
                {
                    let _ = charge_limit::apply_preset(&chosen);
                }
            }
            crate::features::cooling::apply_startup();
            crate::features::gpu_oc::apply_startup();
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
        on_power_change();
        let plugged = win32::get_power_state().plugged_in;
        if plugged {
            let _ = crate::features::performance_mode::restore_ac_preference_on_boot_or_resume();
        } else {
            let _ = crate::features::performance_mode::sync_from_bios();
        }
        notify_refresh();
    });
}

fn on_power_change() {
    if !win32::is_active_console_session() {
        return;
    }
    let p = win32::get_power_state();
    let mut last = LAST_PLUGGED.lock().unwrap();
    if *last == Some(p.plugged_in) {
        return;
    }
    *last = Some(p.plugged_in);
    let target_plugged = p.plugged_in;
    drop(last);

    crate::features::performance_mode::note_power_transition(target_plugged);

    std::thread::spawn(move || {
        static POWER_TX_LOCK: Mutex<()> = Mutex::new(());
        let _guard = POWER_TX_LOCK.lock().unwrap();

        std::thread::sleep(std::time::Duration::from_millis(450));
        let now = win32::get_power_state();
        if now.plugged_in != target_plugged {
            return;
        }

        let _ = crate::features::power_tuning::apply_refresh_for_power_source(target_plugged);
        crate::features::gpu_mux::on_power_change(target_plugged);
        crate::features::power_tuning::handle_power_source_change(target_plugged);
        let restored_perf =
            crate::features::performance_mode::handle_power_source_change(target_plugged);
        crate::features::app_profiles::on_power_source_change();

        if registry::read_hkcu_flag(registry::H_SUPER_KEY, "Charge.Once").unwrap_or(false) {
            if target_plugged {
                let _ = registry::write_hkcu_flag(
                    registry::H_SUPER_KEY,
                    "Charge.OnceSawCharger",
                    Some(true),
                );
            } else if registry::read_hkcu_flag(
                registry::H_SUPER_KEY,
                "Charge.OnceSawCharger",
            )
            .unwrap_or(false)
                && win32::is_elevated()
            {
                let _ = charge_limit::set_charge_once(false, false);
            }
        }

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
            let custom_end = registry::read_hkcu_dword(registry::H_SUPER_KEY, "Charge.CustomEnd")
                .and_then(|v| u8::try_from(v).ok());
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
                        if let Some(total_mins) = charge_limit::estimate_charge_minutes(
                            cur_pct,
                            target_pct,
                            bh.full_mwh,
                            w,
                        ) {
                            let target_s = target_pct.to_string();
                            if total_mins >= 60 {
                                let hs = (total_mins / 60).to_string();
                                let ms = (total_mins % 60).to_string();
                                detail_parts
                                    .push(tf("{0} h {1} min to {2}%", &[&hs, &ms, &target_s]));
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
                        let g = gear.unwrap_or_else(
                            crate::features::performance_mode::current_hunter_gear,
                        );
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
        notify_refresh();
    });
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let tb_msg = TASKBAR_CREATED_MSG.load(Ordering::Relaxed);
    if tb_msg != 0 && msg == tb_msg {
        add_tray_icon(hwnd);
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
                        spawn_tooltip_refresh_throttled(tray_menu::is_dirty());
                        let chosen = tray_menu::show_win32_context_menu(hwnd);
                        MENU_OPEN.store(false, Ordering::SeqCst);
                        if let Some(key) = chosen {
                            crate::maintenance::logger::info(&format!("Tray command: {key}"));
                            handle_tray_cmd(&key, hwnd);
                            tray_menu::mark_dirty();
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
            let pending = registry::read_hkcu_string(registry::H_SUPER_KEY, "App.PendingPage");
            open_or_focus_main_window(pending.as_deref());
            LRESULT(0)
        }
        WM_APP_REFRESH => {
            sync_watchers();
            sync_timers(hwnd);
            crate::ui::game_hud::sync_hotkey(hwnd);
            crate::ui::game_hud::sync_now();
            tray_menu::mark_dirty();
            if wparam.0 == 0 {
                win32::signal_show_event("Local\\MagicDeckUiRefresh");
            }
            LRESULT(0)
        }
        crate::ui::game_hud::WM_APP_GAME_HUD_SYNC => {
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
        WM_APP_QUIT => {
            fast_exit_tray(hwnd);
            LRESULT(0)
        }
        WM_APP_TOOLTIP => {
            if let Some(tip) = PENDING_TOOLTIP.lock().ok().and_then(|mut g| g.take()) {
                update_tray_tooltip(hwnd, &tip);
            }
            LRESULT(0)
        }
        WM_POWERBROADCAST => {
            const PBT_APMRESUMESUSPEND: usize = 0x0007;
            const PBT_APMRESUMEAUTOMATIC: usize = 0x0012;
            tray_menu::mark_dirty();
            if wparam.0 == PBT_APMRESUMEAUTOMATIC || wparam.0 == PBT_APMRESUMESUSPEND {
                on_system_resume();
            } else {
                on_power_change();
                check_battery_alerts();
            }
            sync_timers(hwnd);
            LRESULT(1)
        }
        0x02B1 => {
            tray_menu::mark_dirty();
            if wparam.0 == 7 {
                crate::features::keyboard_light::on_session_lock_change(true);
            } else if wparam.0 == 8 {
                crate::features::keyboard_light::on_session_lock_change(false);
            }
            LRESULT(0)
        }
        WM_SETTINGCHANGE => {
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
            win32::signal_show_event("Local\\MagicDeckUiRefresh");
            LRESULT(0)
        }
        0x0219 /* WM_DEVICECHANGE */ => {
            tray_menu::mark_dirty();
            static SYNC: Mutex<RefreshQueue> = Mutex::new(RefreshQueue { running: false, pending: false });
            if SYNC.lock().unwrap().request(true) {
                std::thread::spawn(|| loop {
                    let _ = devices::sync_touchpad_with_mouse(true);
                    if !SYNC.lock().unwrap().finish() {
                        break;
                    }
                });
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_TRAY_RETRY => {
            add_tray_icon(hwnd);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_IDLE_TRIM => {
            let _ = KillTimer(hwnd, TIMER_IDLE_TRIM);
            std::thread::spawn(win32::trim_idle_memory);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_SCHEDULE => {
            let _ = KillTimer(hwnd, TIMER_SCHEDULE);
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
            remove_tray_icon(hwnd);
            for pn in POWER_NOTIFIES.lock().unwrap().drain(..) {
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
