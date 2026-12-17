use crate::hardware::bios;
use crate::native::registry::{self, H_SUPER_KEY};

const READ_COMMAND: u64 = bios::command(0x03, 0x11, &[]);
const CHARGE_TURBO_READ_CMD: u64 = bios::command(0x06, 0x34, &[]);
const CHARGE_TURBO_SET_CMD: u8 = 0x33;

pub fn decode_charge_turbo(reply: &[u8]) -> Option<bool> {
    if reply.len() < 2 || reply[0] != 0 {
        return None;
    }
    match reply[1] {
        1 => Some(true),
        0 | 2 => Some(false),
        _ => None,
    }
}

/// Probes and reads BIOS Charge Turbo (`0x06 0x34`).
/// Returns `(supported, enabled)`.
pub fn read_charge_turbo() -> (bool, bool) {
    use std::sync::OnceLock;
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    if !crate::native::win32::is_elevated() {
        let sup = registry::read_hkcu_flag(H_SUPER_KEY, "Charge.TurboSupported").unwrap_or(false);
        let en = registry::read_hkcu_flag(H_SUPER_KEY, "Charge.Turbo").unwrap_or(false);
        return (sup, en);
    }
    if let Some(&false) = SUPPORTED.get() {
        return (false, false);
    }
    match bios::try_run(CHARGE_TURBO_READ_CMD).and_then(|r| decode_charge_turbo(&r)) {
        Some(en) => {
            let _ = SUPPORTED.set(true);
            let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Charge.TurboSupported", Some(true));
            let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Charge.Turbo", Some(en));
            (true, en)
        }
        None => {
            let _ = SUPPORTED.set(false);
            let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Charge.TurboSupported", Some(false));
            (false, false)
        }
    }
}

pub fn set_charge_turbo(enabled: bool) -> Result<(), String> {
    let arg = if enabled { 1u8 } else { 0u8 };
    bios::run(bios::command(0x06, CHARGE_TURBO_SET_CMD, &[arg])).map_err(|e| e.to_string())?;
    let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Charge.TurboSupported", Some(true));
    let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Charge.Turbo", Some(enabled));
    Ok(())
}

pub fn range(preset: &str) -> Result<(u8, u8), String> {
    match preset.to_ascii_lowercase().as_str() {
        "home" => Ok((40, 70)),
        "office" => Ok((70, 90)),
        "travel" => Ok((95, 100)),
        "off" => Ok((0, 100)),
        _ => Err(format!("Unknown charge limit preset: {preset}")),
    }
}

pub fn from_range(start: u8, end: u8) -> Option<&'static str> {
    match (start, end) {
        (40, 70) => Some("Home"),
        (70, 90) => Some("Office"),
        (95, 100) => Some("Travel"),
        (0, 100) => Some("Off"),
        _ => None,
    }
}

pub fn read_ec_window() -> (Option<u8>, Option<u8>) {
    bios::try_run(READ_COMMAND)
        .map(|r| (bios::byte(&r, 1), bios::byte(&r, 2)))
        .unwrap_or((None, None))
}

pub fn apply_preset(preset: &str) -> Result<(), String> {
    if let Some((s, e)) = parse_custom_preset(preset) {
        return apply_custom_range(s, e);
    }
    let (start, end) = range(preset)?;
    if start == 0 && end == 100 {
        bios::run(bios::command(0x03, 0x10, &[0, 0])).map_err(|e| e.to_string())?;
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    bios::run(bios::command(0x03, 0x10, &[start, end])).map_err(|e| e.to_string())?;
    if let Some(canonical) = from_range(start, end) {
        let _ = registry::write_hkcu_string(H_SUPER_KEY, "Charge.Current", Some(canonical));
    }
    Ok(())
}

pub fn parse_custom_preset(preset: &str) -> Option<(u8, u8)> {
    let raw = preset.trim();
    let body = raw
        .strip_prefix("Custom:")
        .or_else(|| raw.strip_prefix("custom:"))
        .unwrap_or(raw);
    let (a, b) = body.split_once('-').or_else(|| body.split_once(','))?;
    let start: u8 = a.trim().parse().ok()?;
    let end: u8 = b.trim().parse().ok()?;
    validate_custom_range(start, end).ok()?;
    Some((start, end))
}

pub fn validate_custom_range(start: u8, end: u8) -> Result<(u8, u8), String> {
    if start < 30 || end > 100 || end < start.saturating_add(5) {
        return Err("自定义充电范围需满足：起始 30%~95%，停止高于起始至少 5% 且不超过 100%".into());
    }
    Ok((start, end))
}

pub fn apply_custom_range(start: u8, end: u8) -> Result<(), String> {
    let (s, e) = validate_custom_range(start, end)?;
    bios::run(bios::command(0x03, 0x10, &[s, e])).map_err(|err| err.to_string())?;
    let _ = registry::write_hkcu_dword(H_SUPER_KEY, "Charge.CustomStart", Some(u32::from(s)));
    let _ = registry::write_hkcu_dword(H_SUPER_KEY, "Charge.CustomEnd", Some(u32::from(e)));
    if let Some(canonical) = from_range(s, e) {
        let _ = registry::write_hkcu_string(H_SUPER_KEY, "Charge.Current", Some(canonical));
        let _ = registry::write_hkcu_string(H_SUPER_KEY, "Charge.Chosen", Some(canonical));
    } else {
        let label = format!("Custom:{s}-{e}");
        let _ = registry::write_hkcu_string(H_SUPER_KEY, "Charge.Current", Some(&label));
        let _ = registry::write_hkcu_string(H_SUPER_KEY, "Charge.Chosen", Some(&label));
    }
    let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Charge.Once", None);
    Ok(())
}

pub fn saved_custom_range() -> (u8, u8) {
    let s = registry::read_hkcu_dword(H_SUPER_KEY, "Charge.CustomStart")
        .and_then(|v| u8::try_from(v).ok())
        .unwrap_or(50);
    let e = registry::read_hkcu_dword(H_SUPER_KEY, "Charge.CustomEnd")
        .and_then(|v| u8::try_from(v).ok())
        .unwrap_or(80);
    validate_custom_range(s, e).unwrap_or((50, 80))
}

/// Resolves the active upper charging target percentage (`40..=100`).
/// Respects single-time 100% charge override, built-in presets, `Custom:start-end`, and EC stop byte.
pub fn effective_target_percent(
    once: bool,
    preset: Option<&str>,
    custom_end: Option<u8>,
    ec_end: Option<u8>,
) -> u8 {
    if once {
        return 100;
    }
    if let Some(raw) = preset.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some((_, end)) = parse_custom_preset(raw) {
            return end;
        }
        match raw.to_ascii_lowercase().as_str() {
            "home" => return 70,
            "office" => return 90,
            "travel" | "off" => return 100,
            "custom" => {
                if let Some(end) = custom_end.filter(|&e| (40..=100).contains(&e)) {
                    return end;
                }
            }
            _ => {}
        }
    }
    ec_end
        .filter(|&e| (40..=100).contains(&e))
        .or_else(|| custom_end.filter(|&e| (40..=100).contains(&e)))
        .unwrap_or(100)
}

/// Estimates remaining charging minutes to `target_pct` given battery full capacity (mWh) and charge rate (W).
pub fn estimate_charge_minutes(cur_pct: u8, target_pct: u8, full_mwh: u32, watts: f64) -> Option<u32> {
    let rate_mw = watts.abs() * 1000.0;
    if rate_mw < 1500.0 || full_mwh == 0 || target_pct <= cur_pct {
        return None;
    }
    let rem_mwh = (full_mwh as f64) * ((target_pct - cur_pct) as f64 / 100.0);
    Some(((rem_mwh / rate_mw) * 60.0).round() as u32)
}

pub fn save_chosen(preset: &str) {
    if let Some((s, e)) = parse_custom_preset(preset) {
        let label = format!("Custom:{s}-{e}");
        let _ = registry::write_hkcu_dword(H_SUPER_KEY, "Charge.CustomStart", Some(u32::from(s)));
        let _ = registry::write_hkcu_dword(H_SUPER_KEY, "Charge.CustomEnd", Some(u32::from(e)));
        let _ = registry::write_hkcu_string(H_SUPER_KEY, "Charge.Current", Some(&label));
        let _ = registry::write_hkcu_string(H_SUPER_KEY, "Charge.Chosen", Some(&label));
        let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Charge.Once", None);
        return;
    }
    let canonical = match preset.to_ascii_lowercase().as_str() {
        "home" => "Home",
        "office" => "Office",
        "travel" => "Travel",
        _ => "Off",
    };
    let _ = registry::write_hkcu_string(H_SUPER_KEY, "Charge.Current", Some(canonical));
    let _ = registry::write_hkcu_string(H_SUPER_KEY, "Charge.Chosen", Some(canonical));
    let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Charge.Once", None);
}

pub fn set_charge_once(on: bool, plugged_in: bool) -> Result<(), String> {
    if on {
        crate::hardware::privileged::run_action("charge-limit", "Off", true)?;
        let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Charge.Once", Some(true));
        let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Charge.OnceSawCharger", Some(plugged_in));
    } else {
        let chosen = registry::read_hkcu_string(H_SUPER_KEY, "Charge.Chosen")
            .unwrap_or_else(|| "Home".into());
        crate::hardware::privileged::run_action("charge-limit", &chosen, true)?;
        save_chosen(&chosen);
        let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Charge.OnceSawCharger", None);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_presets_to_ec_windows() {
        assert_eq!(range("Home").unwrap(), (40, 70));
        assert_eq!(range("home").unwrap(), (40, 70));
        assert_eq!(range("OFFICE").unwrap(), (70, 90));
        assert_eq!(range("Travel").unwrap(), (95, 100));
        assert_eq!(range("Off").unwrap(), (0, 100));
        assert!(range("Invalid").is_err());
        assert!(range("").is_err());
        assert_eq!(parse_custom_preset("Custom:50-80"), Some((50, 80)));
        assert_eq!(parse_custom_preset("35,90"), Some((35, 90)));
        assert!(parse_custom_preset("80-50").is_none());
        assert!(parse_custom_preset("20-90").is_none());

        for name in ["Home", "Office", "Travel", "Off"] {
            let (s, e) = range(name).unwrap();
            assert_eq!(from_range(s, e), Some(name));
        }
        assert_eq!(from_range(55, 80), None);
        assert_eq!(from_range(0, 0), None);
    }

    #[test]
    fn decodes_charge_turbo_bios_replies() {
        assert_eq!(decode_charge_turbo(&[0x00, 0x01]), Some(true));
        assert_eq!(decode_charge_turbo(&[0x00, 0x00]), Some(false));
        assert_eq!(decode_charge_turbo(&[0x00, 0x02]), Some(false));
        assert_eq!(decode_charge_turbo(&[0x01, 0x01]), None);
        assert_eq!(decode_charge_turbo(&[0x00]), None);
    }

    #[test]
    fn resolves_effective_target_percent_for_presets_custom_and_once() {
        assert_eq!(effective_target_percent(false, Some("Home"), None, None), 70);
        assert_eq!(effective_target_percent(false, Some("Office"), None, None), 90);
        assert_eq!(effective_target_percent(false, Some("Travel"), None, None), 100);
        assert_eq!(effective_target_percent(false, Some("Off"), None, None), 100);
        assert_eq!(
            effective_target_percent(false, Some("Custom:70-85"), Some(80), Some(90)),
            85
        );
        assert_eq!(
            effective_target_percent(false, Some("Custom"), Some(80), None),
            80
        );
        assert_eq!(effective_target_percent(false, None, None, Some(85)), 85);
        assert_eq!(effective_target_percent(false, None, None, None), 100);
        // Single-time 100% charge overrides any limit preset or custom range
        assert_eq!(
            effective_target_percent(true, Some("Custom:70-85"), Some(85), Some(85)),
            100
        );
        assert_eq!(effective_target_percent(true, Some("Home"), None, None), 100);
        // ETA calculation respects custom threshold 85%
        assert_eq!(estimate_charge_minutes(55, 85, 75_000, 30.0), Some(45));
        assert_eq!(estimate_charge_minutes(85, 85, 75_000, 30.0), None);
    }
}
