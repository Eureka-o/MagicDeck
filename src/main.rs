#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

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
    if args.first().is_some_and(|a| a == "--version" || a == "-V") {
        win32::attach_parent_console();
        println!("MagicDeck {}", maintenance::version::display_version());
        std::process::exit(0);
    }
    let elevated = win32::is_elevated();
    let _ = hardening::apply(elevated);
    win32::ensure_normal_priority();
    logger::init(elevated, &args);
    std::panic::set_hook(Box::new(|info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".into());
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "unknown panic payload".to_string()
        };
        logger::error(&format!("PANIC at {loc}: {payload}"));
    }));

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
            if !win32::is_elevated() {
                match win32::run_elevated_self(&format!("--install {opts}")) {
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
            if !win32::is_elevated() {
                match win32::run_elevated_self(&format!("--uninstall {opts}")) {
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
                    std::process::exit(1);
                }
            }
        }
        if let Some(name) = first.strip_prefix("--set-") {
            let value = args.get(1).map(String::as_str).unwrap_or("");
            match privileged::run_local(name, value) {
                Ok(()) => std::process::exit(0),
                Err(err) => {
                    eprintln!("Error: {err}");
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
            let mut acquired = win32::acquire_single_instance("Local\\MagicDeckSingleInstance");
            if !acquired {
                // During an update (especially from an older build), wait up to ~5s for the previous
                // instance to release its mutex before giving up.
                for _ in 0..35 {
                    std::thread::sleep(std::time::Duration::from_millis(150));
                    if win32::acquire_single_instance("Local\\MagicDeckSingleInstance") {
                        acquired = true;
                        break;
                    }
                }
            }
            if !acquired {
                logger::info("Another tray instance is already running; exiting");
                std::process::exit(0);
            }
            reactor::run(reactor::LaunchMode::Tray);
            return;
        }

        if window_mode {
            if !elevated && !args.iter().any(|a| a == "--no-elevate") {
                let joined = args.join(" ");
                if win32::spawn_elevated_self(&joined) {
                    std::process::exit(0);
                }
            }
            if let Some(ref p) = window_page {
                let _ = crate::native::registry::write_hkcu_string(
                    crate::native::registry::H_SUPER_KEY,
                    "App.PendingPage",
                    Some(p),
                );
            }
            if !win32::acquire_single_instance("Local\\MagicDeckUiSingleInstance") {
                logger::info("UI window already open; focusing existing window");
                win32::signal_show_event("Local\\MagicDeckUiShow");
                std::process::exit(0);
            }
            reactor::run(reactor::LaunchMode::Window(window_page));
            return;
        }

        // Standard launch (Start Menu / Desktop shortcut / post-install):
        // Ask running tray daemon to open `--window` cleanly (inherits tray elevation, 0 UAC).
        if win32::is_single_instance_running("Local\\MagicDeckSingleInstance") {
            let _ = crate::native::registry::write_hkcu_string(
                crate::native::registry::H_SUPER_KEY,
                "App.PendingPage",
                None,
            );
            if !win32::signal_show_event("Local\\MagicDeckUiShow") {
                win32::signal_show_event("Local\\MagicDeckShow");
            }
            std::process::exit(0);
        }

        if !elevated && !args.iter().any(|a| a == "--no-elevate") {
            let joined = args.join(" ");
            if win32::spawn_elevated_self(&joined) {
                std::process::exit(0);
            }
        }

        // Tray isn't running yet: start background tray daemon first, then open MainWindow cleanly.
        let _ = win32::spawn_self("--tray");
        if !win32::acquire_single_instance("Local\\MagicDeckUiSingleInstance") {
            win32::signal_show_event("Local\\MagicDeckUiShow");
            std::process::exit(0);
        }
        reactor::run(reactor::LaunchMode::Window(None));
    } else if !win32::acquire_single_instance("Local\\MagicDeckSetupInstance") {
        std::process::exit(0);
    } else {
        reactor::run(reactor::LaunchMode::Setup);
    }
}
