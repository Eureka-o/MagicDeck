#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(not(feature = "ui-winui"))]
compile_error!("MagicDeck requires the ui-winui feature");

pub mod runtime;
pub mod app;
pub mod features;
pub mod hardware;
pub mod i18n;
pub mod maintenance;
pub mod native;
pub mod reactor;
pub mod state;
pub mod ui;

use hardware::privileged;
use maintenance::{installer, logger};
use native::{hardening, win32};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "--auto-theme-action") {
        let code = args
            .get(1)
            .and_then(|raw| crate::features::auto_theme::notify::parse_request(raw))
            .and_then(|(action, target)| {
                crate::features::auto_theme::notify::enqueue_action(action, target).ok()
            })
            .map(|()| 0)
            .unwrap_or(2);
        std::process::exit(code);
    }
    if args.first().is_some_and(|a| a == "--version" || a == "-V") {
        win32::attach_parent_console();
        println!("MagicDeck {}", maintenance::version::display_version());
        std::process::exit(0);
    }
    let elevated = win32::is_elevated();
    let _ = hardening::apply(elevated);
    win32::ensure_normal_priority();
    logger::init(elevated, &args);

    if args.first().is_some_and(|arg| arg == "--tray-restart" || arg == "--tray-restart-supervisor") {
        if let Err(e) = run_tray_restart_command(&args) {
            logger::error(&e);
            std::process::exit(1);
        }
        return;
    }

    if let Some(first) = args.first() {
        if first == "--install" {
            let opts = args.get(1).map(String::as_str).unwrap_or("1,1");
            let mut parts = opts.split(',');
            let start = parts.next().unwrap_or("1") == "1";
            let rec = parts.next().unwrap_or("1") == "1";
            let disable_oem = match parts.next() {
                Some(v) => v == "1",
                None => crate::features::pc_manager_compat::read_mode() == "full",
            };
            let norm = format!(
                "{},{},{}",
                if start { 1 } else { 0 },
                if rec { 1 } else { 0 },
                if disable_oem { 1 } else { 0 }
            );
            if !win32::is_elevated() {
                let cmdline = win32::join_win_args(&["--install", &norm]);
                match win32::run_elevated_self(&cmdline) {
                    Ok(code) => std::process::exit(code as i32),
                    Err(e) => {
                        eprintln!("Error: {e}");
                        std::process::exit(1);
                    }
                }
            }
            match installer::install_local(start, rec, disable_oem) {
                Ok(()) => std::process::exit(0),
                Err(e) => {
                    eprintln!("Install error: {e}");
                    std::process::exit(1);
                }
            }
        }
        if first == "--uninstall" {
            let opts = args.get(1).map(String::as_str).unwrap_or("0,0");
            let mut parts = opts.split(',');
            let keep = parts.next().unwrap_or("0") == "1";
            let reset = parts.next().unwrap_or("0") == "1";
            let norm = format!("{},{}", if keep { 1 } else { 0 }, if reset { 1 } else { 0 });
            if !win32::is_elevated() {
                let cmdline = win32::join_win_args(&["--uninstall", &norm]);
                match win32::run_elevated_self(&cmdline) {
                    Ok(code) => std::process::exit(code as i32),
                    Err(e) => {
                        eprintln!("Error: {e}");
                        std::process::exit(1);
                    }
                }
            }
            match installer::uninstall_local(keep, reset) {
                Ok(()) => std::process::exit(0),
                Err(e) => {
                    eprintln!("Uninstall error: {e}");
                    if e.starts_with("卸载已中止") {
                        std::process::exit(installer::EXIT_OEM_RESTORE_REQUIRED as i32);
                    }
                    std::process::exit(1);
                }
            }
        }
        if let Some(name) = first.strip_prefix("--set-") {
            if args.len() > 2 {
                eprintln!("Error: unexpected extra arguments for --set-{name}");
                std::process::exit(2);
            }
            let value = args.get(1).map(String::as_str).unwrap_or("");
            match privileged::run_local_detailed(name, value) {
                Ok(privileged::PrivilegedOutcome::Applied) => std::process::exit(0),
                Ok(privileged::PrivilegedOutcome::AppliedNeedsReboot) => {
                    std::process::exit(privileged::EXIT_CODE_OK_REBOOT_NEEDED as i32)
                }
                Ok(privileged::PrivilegedOutcome::Unconfirmed) => {
                    std::process::exit(privileged::EXIT_CODE_UNCONFIRMED as i32)
                }
                Err(err) => {
                    eprintln!("Error: {err}");
                    if native::wmi::is_result_unknown(&err) {
                        std::process::exit(privileged::EXIT_CODE_UNCONFIRMED as i32);
                    }
                    std::process::exit(1);
                }
            }
        }
        if first == "--takeover-oem" {
            if !win32::is_elevated() {
                match win32::run_elevated_self("--takeover-oem") {
                    Ok(code) => std::process::exit(code as i32),
                    Err(e) => {
                        eprintln!("Error: {e}");
                        std::process::exit(1);
                    }
                }
            }
            match installer::take_over_oem_osd() {
                Ok(()) => std::process::exit(0),
                Err(e) => {
                    eprintln!("Takeover error: {e}");
                    std::process::exit(1);
                }
            }
        }
        if first == "--restore-oem" {
            if !win32::is_elevated() {
                match win32::run_elevated_self("--restore-oem") {
                    Ok(code) => std::process::exit(code as i32),
                    Err(e) => {
                        eprintln!("Error: {e}");
                        std::process::exit(1);
                    }
                }
            }
            match installer::restore_oem_osd() {
                Ok(()) => std::process::exit(0),
                Err(e) => {
                    eprintln!("Restore error: {e}");
                    std::process::exit(1);
                }
            }
        }
        if first == "--self-test" {
            std::process::exit(maintenance::self_test::run());
        }
        if first == "--apply-startup" {
            std::process::exit(reactor::run_apply_startup_cli());
        }
        if first == "--reconcile-autostart" {
            let is_fresh = args.get(1).is_some_and(|a| a == "fresh");
            match maintenance::autostart::reconcile_on_install(is_fresh) {
                Ok(()) => std::process::exit(0),
                Err(e) => {
                    eprintln!("Autostart reconcile error: {e}");
                    std::process::exit(1);
                }
            }
        }
    }

    // Treat legacy `--agent` autostart flag strictly as tray-only so leftover tasks never open the UI window.
    let start_in_tray = args
        .iter()
        .any(|a| maintenance::autostart::is_tray_launch_arg(a));
    let window_pos = args.iter().position(|a| a == "--window");
    let window_mode = window_pos.is_some();
    let window_page = window_pos.and_then(|i| {
        args.get(i + 1)
            .filter(|s| !s.starts_with("--"))
            .cloned()
    });

    if installer::is_installed_copy() {
        let _ = std::fs::remove_file(installer::install_dir().join("MagicDeck.exe.old"));
        if start_in_tray {
            match acquire_tray_instance() {
                win32::SingleInstanceStatus::Acquired => {
                    reactor::run(reactor::LaunchMode::Tray);
                    return;
                }
                win32::SingleInstanceStatus::AlreadyRunning => {
                    logger::info("Another tray instance is already running; exiting");
                    std::process::exit(0);
                }
                win32::SingleInstanceStatus::Error => {
                    logger::error("Failed to create tray single-instance mutex; aborting startup");
                    std::process::exit(1);
                }
            }
        }

        if window_mode {
            if !elevated && !args.iter().any(|a| a == "--no-elevate") {
                let joined = win32::join_win_args(&args);
                if win32::spawn_elevated_self(&joined) {
                    std::process::exit(0);
                }
            }
            match win32::acquire_single_instance_status("Local\\MagicDeckUiSingleInstance") {
                win32::SingleInstanceStatus::Acquired => {}
                win32::SingleInstanceStatus::AlreadyRunning => {
                    logger::info("UI window already open; focusing existing window");
                    if let Err(err) = runtime::launch::write_pending_page(window_page.as_deref()) {
                        logger::warn(&err);
                    }
                    if !runtime::launch::signal_ui_show_with_retry() {
                        logger::warn("UI show event unavailable");
                        std::process::exit(1);
                    }
                    std::process::exit(0);
                }
                win32::SingleInstanceStatus::Error => {
                    logger::error("Failed to create UI single-instance mutex; exiting");
                    std::process::exit(1);
                }
            }
            reactor::run(reactor::LaunchMode::Window(window_page));
            return;
        }

        // Standard launch (Start Menu / Desktop shortcut / post-install):
        // Ask running tray daemon to open `--window` cleanly (inherits tray elevation, 0 UAC).
        if win32::is_single_instance_running(win32::TRAY_INSTANCE_MUTEX) {
            if let Err(err) = runtime::launch::write_pending_page(None) {
                logger::warn(&err);
            }
            if !win32::signal_show_event("Local\\MagicDeckUiShow") {
                win32::signal_show_event("Local\\MagicDeckShow");
            }
            std::process::exit(0);
        }

        if !elevated && !args.iter().any(|a| a == "--no-elevate") {
            let joined = win32::join_win_args(&args);
            if win32::spawn_elevated_self(&joined) {
                std::process::exit(0);
            }
        }

        // Tray isn't running yet: start background tray daemon first, then open MainWindow cleanly.
        let _ = win32::spawn_self("--tray");
        if win32::acquire_single_instance_status("Local\\MagicDeckUiSingleInstance")
            != win32::SingleInstanceStatus::Acquired
        {
            let _ = runtime::launch::write_pending_page(None);
            if !runtime::launch::signal_ui_show_with_retry() {
                logger::warn("UI show event unavailable");
                std::process::exit(1);
            }
            std::process::exit(0);
        }
        reactor::run(reactor::LaunchMode::Window(None));
    } else if win32::acquire_single_instance_status("Local\\MagicDeckSetupInstance")
        != win32::SingleInstanceStatus::Acquired
    {
        std::process::exit(0);
    } else {
        reactor::run(reactor::LaunchMode::Setup);
    }
}

fn acquire_tray_instance() -> win32::SingleInstanceStatus {
    // Preserve the short mutex retry for ordinary update/autostart races. An
    // actual handoff already waited on the exact retiring process before launch.
    let mut status = win32::acquire_single_instance_status(win32::TRAY_INSTANCE_MUTEX);
    for _ in 0..40 {
        if status != win32::SingleInstanceStatus::AlreadyRunning {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(150));
        status = win32::acquire_single_instance_status(win32::TRAY_INSTANCE_MUTEX);
    }
    status
}

fn run_tray_restart_command(args: &[String]) -> Result<(), String> {
    let [command, id, mode] = args else {
        return Err("Invalid tray handoff arguments".into());
    };
    if !installer::is_installed_copy() {
        return Err("Tray handoff requires the installed executable".into());
    }
    let request = win32::TrayRestartRequest::open(Some(id))
        .map_err(|e| format!("Tray handoff request unavailable: {e}"))?;
    if command == "--tray-restart-supervisor" {
        let predecessor = mode.parse::<u32>().map_err(|_| "Invalid tray predecessor PID")?;
        return reactor::supervise_tray_restart(request, predecessor);
    }

    let attempt = win32::TrayRestartAttempt::parse(mode).ok_or("Invalid tray handoff attempt")?;
    match acquire_tray_instance() {
        win32::SingleInstanceStatus::Acquired => reactor::run_tray_restart(attempt, request.into_ready(attempt)),
        win32::SingleInstanceStatus::AlreadyRunning => Err("Tray handoff lost the single-instance mutex to another tray".into()),
        win32::SingleInstanceStatus::Error => Err("Failed to create tray single-instance mutex during handoff".into()),
    }
}
