use crate::native::registry::{self, H_SUPER_KEY};
use crate::native::win32::{self, HidDevice};

const REPORT_ID: u8 = 0x0E;
const VENDOR_PAGE: u16 = 0xFF00;
const MODELS: [(u16, u16); 2] = [(0x27C6, 0x0F9A), (0x35CC, 0x0104)];

#[derive(Clone, Copy)]
pub enum TouchpadCmd {
    PressSensitivity = 0x01,
    Vibration = 0x02,
    BrightnessEdge = 0x07,
    VolumeEdge = 0x08,
    KnuckleScreenshot = 0x0B,
}

fn is_model(dev: &HidDevice) -> bool {
    MODELS.contains(&(dev.vendor_id, dev.product_id))
}

fn find_control() -> Option<HidDevice> {
    win32::list_hid_devices().into_iter().find(|d| {
        is_model(d) && d.usage_page == VENDOR_PAGE && d.usage == 0x01 && d.output_report_len >= 3
    })
}

pub fn is_present() -> bool {
    find_control().is_some()
}

fn build_report(report_len: usize, cmd: TouchpadCmd, value: u8) -> Vec<u8> {
    let mut report = vec![0u8; report_len.max(3)];
    report[0] = REPORT_ID;
    report[1] = cmd as u8;
    report[2] = value;
    report
}

pub fn send(cmd: TouchpadCmd, value: u8) -> Result<(), String> {
    let dev = find_control().ok_or_else(|| "There is no HONOR touchpad on this laptop.".to_string())?;
    let report = build_report(usize::from(dev.output_report_len), cmd, value);
    win32::write_hid_report(&dev.path, &report)
}

fn parse_vibration(level: &str) -> Result<(u8, &'static str), String> {
    match level.to_ascii_lowercase().as_str() {
        "soft" | "0" => Ok((0u8, "Soft")),
        "medium" | "1" => Ok((1u8, "Medium")),
        "strong" | "2" => Ok((2u8, "Strong")),
        _ => Err(format!("Unknown touchpad vibration: {level}")),
    }
}

pub fn set_vibration(level: &str) -> Result<(), String> {
    let (val, canonical) = parse_vibration(level)?;
    send(TouchpadCmd::Vibration, val)?;
    registry::write_hkcu_string(H_SUPER_KEY, "Touchpad.Vibration", Some(canonical))
}

fn parse_press(press: &str) -> Result<(u8, &'static str), String> {
    match press.to_ascii_lowercase().as_str() {
        "lesssensitive" | "less" | "0" => Ok((0u8, "LessSensitive")),
        "moresensitive" | "more" | "1" => Ok((1u8, "MoreSensitive")),
        _ => Err(format!("Unknown touchpad press sensitivity: {press}")),
    }
}

pub fn set_press(press: &str) -> Result<(), String> {
    let (val, canonical) = parse_press(press)?;
    send(TouchpadCmd::PressSensitivity, val)?;
    registry::write_hkcu_string(H_SUPER_KEY, "Touchpad.PressSensitivity", Some(canonical))
}

fn parse_edge(edge: &str) -> Result<(TouchpadCmd, &'static str), String> {
    match edge.to_ascii_lowercase().as_str() {
        "brightness" => Ok((TouchpadCmd::BrightnessEdge, "Touchpad.Edge.Brightness")),
        "volume" => Ok((TouchpadCmd::VolumeEdge, "Touchpad.Edge.Volume")),
        _ => Err(format!("Unknown touchpad edge: {edge}")),
    }
}

pub fn set_edge(edge: &str, on: bool) -> Result<(), String> {
    let (cmd, key) = parse_edge(edge)?;
    send(cmd, if on { 1 } else { 0 })?;
    registry::write_hkcu_flag(H_SUPER_KEY, key, Some(on))
}

pub fn set_knuckle_screenshot(on: bool) -> Result<(), String> {
    send(TouchpadCmd::KnuckleScreenshot, if on { 1 } else { 0 })?;
    registry::write_hkcu_flag(H_SUPER_KEY, "Touchpad.KnuckleScreenshot", Some(on))
}

pub fn reapply() {
    if !is_present() {
        return;
    }
    if let Some(v) = registry::read_hkcu_string(H_SUPER_KEY, "Touchpad.Vibration") {
        let _ = set_vibration(&v);
    }
    if let Some(p) = registry::read_hkcu_string(H_SUPER_KEY, "Touchpad.PressSensitivity") {
        let _ = set_press(&p);
    }
    if let Some(b) = registry::read_hkcu_flag(H_SUPER_KEY, "Touchpad.Edge.Brightness") {
        let _ = send(TouchpadCmd::BrightnessEdge, if b { 1 } else { 0 });
    }
    if let Some(v) = registry::read_hkcu_flag(H_SUPER_KEY, "Touchpad.Edge.Volume") {
        let _ = send(TouchpadCmd::VolumeEdge, if v { 1 } else { 0 });
    }
    if let Some(k) = registry::read_hkcu_flag(H_SUPER_KEY, "Touchpad.KnuckleScreenshot") {
        let _ = send(TouchpadCmd::KnuckleScreenshot, if k { 1 } else { 0 });
    }
}

/// Steps display brightness up (`up = true`) or down (`up = false`).
/// Tries HONOR ACPI-WMI `06 35 <0|1>` first (native firmware step + Windows OSD),
/// and falls back to `WmiMonitorBrightnessMethods.WmiSetBrightness` (±3%) if unavailable.
fn step_brightness(up: bool) {
    use std::os::windows::process::CommandExt;
    let dir = if up { 0u8 } else { 1u8 };
    if crate::hardware::bios::try_run(crate::hardware::bios::command(0x06, 0x35, &[dir])).is_some()
    {
        return;
    }
    let delta: i32 = if up { 3 } else { -3 };
    let script = format!(
        "$m = Get-CimInstance -Namespace root/WMI -ClassName WmiMonitorBrightness -ErrorAction SilentlyContinue | Select-Object -First 1; \
         $w = Get-CimInstance -Namespace root/WMI -ClassName WmiMonitorBrightnessMethods -ErrorAction SilentlyContinue | Select-Object -First 1; \
         if ($m -and $w) {{ $next = [Math]::Clamp([int]$m.CurrentBrightness + ({delta}), 0, 100); $w | Invoke-CimMethod -MethodName WmiSetBrightness -Arguments @{{ Timeout = 0; Brightness = [byte]$next }} | Out-Null }}"
    );
    let _ = std::process::Command::new("powershell")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &script])
        .creation_flags(0x0800_0000)
        .status();
}

/// Starts background HID event readers for left-edge brightness swipe (`0x03`),
/// right-edge volume swipe (`0x04`), and knuckle double-tap screenshot (`0x06`).
/// Automatically re-opens the HID handle if sleep/driver restart closes it.
pub fn start_event_listeners() {
    use std::io::Read;
    use std::os::windows::fs::OpenOptionsExt;

    let count = win32::list_hid_devices()
        .into_iter()
        .filter(|d| is_model(d) && d.usage_page >= VENDOR_PAGE)
        .count();
    if count == 0 {
        return;
    }

    for idx in 0..count {
        std::thread::spawn(move || loop {
            let sources: Vec<HidDevice> = win32::list_hid_devices()
                .into_iter()
                .filter(|d| is_model(d) && d.usage_page >= VENDOR_PAGE)
                .collect();
            let Some(src) = sources.into_iter().nth(idx) else {
                std::thread::sleep(std::time::Duration::from_secs(3));
                continue;
            };
            let Ok(mut file) = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(3)
                .open(&src.path)
            else {
                std::thread::sleep(std::time::Duration::from_secs(3));
                continue;
            };
            let size = usize::from(src.input_report_len.max(64));
            let mut buf = vec![0u8; size];
            let mut last_bright_step = std::time::Instant::now()
                .checked_sub(std::time::Duration::from_secs(1))
                .unwrap_or_else(std::time::Instant::now);
            let mut last_vol_step = last_bright_step;

            while let Ok(n) = file.read(&mut buf) {
                if n == 0 {
                    break;
                }
                if n < 3 || buf[0] != REPORT_ID {
                    continue;
                }
                match buf[1] {
                    0x03 if (buf[2] == 1 || buf[2] == 2) => {
                        if registry::read_hkcu_flag(H_SUPER_KEY, "Touchpad.Edge.Brightness")
                            .unwrap_or(true)
                            && last_bright_step.elapsed().as_millis() >= 150
                        {
                            last_bright_step = std::time::Instant::now();
                            step_brightness(buf[2] == 1);
                        }
                    }
                    0x04 if (buf[2] == 1 || buf[2] == 2) => {
                        if registry::read_hkcu_flag(H_SUPER_KEY, "Touchpad.Edge.Volume")
                            .unwrap_or(true)
                            && last_vol_step.elapsed().as_millis() >= 150
                        {
                            last_vol_step = std::time::Instant::now();
                            win32::tap_key(if buf[2] == 1 { 0xAF } else { 0xAE });
                        }
                    }
                    0x06 => {
                        if registry::read_hkcu_flag(H_SUPER_KEY, "Touchpad.KnuckleScreenshot")
                            .unwrap_or(false)
                        {
                            let _ = win32::open_shell_target("ms-screenclip:");
                        }
                    }
                    _ => {}
                }
            }
            // Wait briefly after sleep or HID disconnect before re-opening handle
            std::thread::sleep(std::time::Duration::from_secs(2));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_goodix_hid_output_reports_correctly() {
        let r = build_report(0, TouchpadCmd::Vibration, 2);
        assert_eq!(r, vec![0x0E, 0x02, 0x02]);

        let padded = build_report(8, TouchpadCmd::KnuckleScreenshot, 1);
        assert_eq!(padded.len(), 8);
        assert_eq!(&padded[..3], &[0x0E, 0x0B, 0x01]);
        assert!(padded[3..].iter().all(|&b| b == 0));
    }

    #[test]
    fn parses_vibration_press_and_edge_options() {
        assert_eq!(parse_vibration("soft").unwrap(), (0, "Soft"));
        assert_eq!(parse_vibration("1").unwrap(), (1, "Medium"));
        assert_eq!(parse_vibration("STRONG").unwrap(), (2, "Strong"));
        assert!(parse_vibration("turbo").is_err());

        assert_eq!(parse_press("less").unwrap(), (0, "LessSensitive"));
        assert_eq!(parse_press("MoreSensitive").unwrap(), (1, "MoreSensitive"));
        assert!(parse_press("extreme").is_err());

        assert_eq!(parse_edge("brightness").unwrap().1, "Touchpad.Edge.Brightness");
        assert_eq!(parse_edge("VOLUME").unwrap().1, "Touchpad.Edge.Volume");
        assert!(parse_edge("top").is_err());
    }

    #[test]
    fn matches_known_goodix_touchpad_vid_pid_pairs() {
        let mk = |vid, pid| HidDevice {
            path: String::new(),
            vendor_id: vid,
            product_id: pid,
            usage_page: VENDOR_PAGE,
            usage: 0x01,
            input_report_len: 64,
            output_report_len: 3,
        };
        assert!(is_model(&mk(0x27C6, 0x0F9A)));
        assert!(is_model(&mk(0x35CC, 0x0104)));
        assert!(!is_model(&mk(0x046D, 0xC548)));
    }
}
