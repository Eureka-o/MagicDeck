//! `--self-test`: runs non-destructive end-to-end checks on the compiled binary
//! (WMI/COM, specs, battery, display, i18n, Direct2D/OSD masks, snapshot JSON, memory)
//! without mutating any user or hardware setting. Logs every check and returns exit code 0/1.

use crate::hardware::{specs, vendor};
use crate::i18n;
use crate::maintenance::logger;
use crate::native::{battery, win32, wmi};
use crate::state;
use crate::ui::d2d::D2dContext;
use crate::ui::osd_window::{self, PopupIcon};
use crate::ui::theme::Rgba;
use std::fmt::Write as _;

#[repr(C)]
#[derive(Default)]
struct ProcessMemoryCountersEx {
    cb: u32,
    page_fault_count: u32,
    peak_working_set_size: usize,
    working_set_size: usize,
    quota_peak_paged_pool_usage: usize,
    quota_paged_pool_usage: usize,
    quota_peak_non_paged_pool_usage: usize,
    quota_non_paged_pool_usage: usize,
    pagefile_usage: usize,
    peak_pagefile_usage: usize,
    private_usage: usize,
}

extern "system" {
    fn K32GetProcessMemoryInfo(
        process: *mut core::ffi::c_void,
        ppsmemcounters: *mut ProcessMemoryCountersEx,
        cb: u32,
    ) -> i32;
}

fn read_memory_mb() -> Result<(f64, f64), String> {
    let mut pmc = ProcessMemoryCountersEx {
        cb: std::mem::size_of::<ProcessMemoryCountersEx>() as u32,
        ..Default::default()
    };
    let ok = unsafe {
        let cur = windows::Win32::System::Threading::GetCurrentProcess();
        K32GetProcessMemoryInfo(cur.0, &mut pmc, pmc.cb)
    };
    if ok == 0 {
        return Err("K32GetProcessMemoryInfo failed".into());
    }
    let ws_mb = pmc.working_set_size as f64 / (1024.0 * 1024.0);
    let priv_mb = pmc.private_usage as f64 / (1024.0 * 1024.0);
    Ok((priv_mb, ws_mb))
}

pub fn run() -> i32 {
    win32::attach_parent_console();

    let mut failed = 0usize;
    let mut report = format!("MagicDeck {}\n", crate::maintenance::version::display_version());
    let mut check = |name: &str, f: &dyn Fn() -> Result<String, String>| match f() {
        Ok(detail) => {
            let line = format!("[PASS] {name}: {detail}");
            logger::info(&format!("Self-test {line}"));
            let _ = writeln!(report, "{line}");
        }
        Err(err) => {
            failed += 1;
            let line = format!("[FAIL] {name}: {err}");
            logger::error(&format!("Self-test {line}"));
            let _ = writeln!(report, "{line}");
        }
    };

    check("WMI query", &|| {
        wmi::query_first_string(r"root\cimv2", "SELECT Name FROM Win32_Processor", "Name")
    });

    check("Specs & vendor", &|| {
        let s = specs::read_specs();
        let v = vendor::LaptopVendor::detect();
        if s.laptop_name.trim().is_empty() {
            return Err("empty laptop name".into());
        }
        Ok(format!(
            "{} (vendor={:?}, {}, RAM={:?} GB)",
            s.laptop_name, v, s.laptop_details, s.ram_gb
        ))
    });

    check("Power & battery", &|| {
        let st = battery::read_power_status();
        let health = battery::read_health()
            .map(|h| format!("health {}%", h.health_percent))
            .unwrap_or_else(|| "no battery".into());
        Ok(format!(
            "ac={}, pct={:?}, {health}",
            st.plugged_in, st.percent
        ))
    });

    check("Built-in display", &|| {
        match win32::get_built_in_display_info() {
            Some(d) => Ok(format!(
                "{} Hz (available {:?})",
                d.current_hz.unwrap_or(0),
                d.available_hz
            )),
            None => Ok("no built-in panel detected".into()),
        }
    });

    check("i18n tables", &|| {
        let lang = i18n::resolved_lang();
        let sample = i18n::t("Power mode");
        if sample.trim().is_empty() {
            return Err("empty translation".into());
        }
        Ok(format!("lang={lang}, sample='{sample}'"))
    });

    check("Direct2D & OSD masks", &|| {
        let d2d = D2dContext::new()?;
        let w = d2d.measure_width("MagicDeck Self-Test", 14.0, true);
        let cached_width = d2d.measure_width("MagicDeck Self-Test", 14.0, true);
        let _ = d2d.measure_height("MagicDeck Self-Test", 40.0, 14.0, true);
        let after_wrap = d2d.measure_width("MagicDeck Self-Test", 14.0, true);
        if w != cached_width || w != after_wrap {
            return Err("text format cache changed measurement after another style".into());
        }
        if !(w > 10.0 && w.is_finite()) {
            return Err(format!("invalid text width {w}"));
        }
        let white = Rgba::new(255, 255, 255, 1.0);
        for icon in [
            PopupIcon::PowerBalanced,
            PopupIcon::PowerPerformance,
            PopupIcon::PowerHunter,
            PopupIcon::PowerFail,
        ] {
            let mask = icon
                .alpha_mask()
                .ok_or_else(|| format!("missing alpha mask for {icon:?}"))?;
            let bgra = osd_window::tint_alpha_mask(mask, white);
            if bgra.len() != mask.len() * 4 {
                return Err("unexpected BGRA buffer size".into());
            }
        }
        Ok(format!("D2D ok (text width={w:.1} DIP, 4 power masks ok)"))
    });

    check("State snapshot JSON", &|| {
        let snap = state::collect_snapshot(false);
        let json = serde_json::to_string(&snap).map_err(|e| e.to_string())?;
        Ok(format!(
            "{} bytes, elevated={}",
            json.len(),
            snap.app.elevated
        ))
    });

    check("Live telemetry preserves settings", &|| {
        let mut snap = state::collect_snapshot(false);
        let before = serde_json::to_value(&snap).map_err(|e| e.to_string())?;
        snap.apply_live(state::collect_live_snapshot());
        let after = serde_json::to_value(&snap).map_err(|e| e.to_string())?;
        for key in ["charge","keyboard","hotkeys","touchpad","performance","powerTuning","appProfiles","pcManagerCompat","gpuMux","gpuOc","cooling","app"] {
            if before.get(key).is_none() || before.get(key) != after.get(key) { return Err(format!("live telemetry changed {key}")); }
        }
        Ok("live data merged without replacing existing settings".into())
    });

    check("Security Center provider query", &|| {
        // Windows Server may not provide WSC; unavailable is a legitimate
        // result, never evidence that antivirus is healthy.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(crate::features::security::query_av_health());
        });
        match rx.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(health) => Ok(format!("Windows provider result: {health:?}")),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Ok("Windows provider timed out; UI handles this as unavailable".into()),
            Err(e) => Err(format!("provider worker ended unexpectedly: {e}")),
        }
    });

    check("Wi-Fi adapter (native)", &|| {
        let wifi = crate::features::devices::is_wifi_enabled();
        Ok(format!("{wifi:?}"))
    });

    check("Process memory", &|| {
        win32::trim_working_set();
        let (priv_mb, ws_mb) = read_memory_mb()?;
        Ok(format!("{priv_mb:.1} MB private, {ws_mb:.1} MB working set"))
    });

    let summary = if failed == 0 {
        "Self-test passed (all checks ok)".to_string()
    } else {
        format!("Self-test failed ({failed} check(s) failed)")
    };
    logger::info(&summary);
    let _ = writeln!(report, "{summary}");
    print!("{report}");

    if failed == 0 { 0 } else { 1 }
}
