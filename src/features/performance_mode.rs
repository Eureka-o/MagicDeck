use crate::hardware::bios::{self, BiosError};
use crate::maintenance::logger;
use crate::native::registry::{self, H_SUPER_KEY};
use crate::native::win32;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const GROUP: u8 = 0x04;
const READ_CMD: u8 = 0x0E;
const SET_CMD: u8 = 0x0F;
const SPPM_GROUP: u8 = 0x07;
const SPPM_GEAR_CMD: u8 = 0x0D;
const HONOR_PERF_KEY: &str = r"Software\HONOR\PCManager\Performance";

static LAST_UNPLUG_MS: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Records AC/DC transitions so EC-triggered `PERF_OFF` events on unplug do not erase AC preferences.
pub fn note_power_transition(plugged_in: bool) {
    if !plugged_in {
        LAST_UNPLUG_MS.store(now_ms(), Ordering::SeqCst);
    }
}

pub fn is_recent_unplug_or_battery() -> bool {
    if !win32::get_power_state().plugged_in {
        return true;
    }
    let last = LAST_UNPLUG_MS.load(Ordering::SeqCst);
    last != 0 && now_ms().saturating_sub(last) < 3500
}

pub fn decode_state(val: u8) -> Option<&'static str> {
    match val {
        0 => Some("Smart"),
        1 => Some("Performance"),
        3 => Some("Hunter"),
        _ => None,
    }
}

pub fn encode_state(state: &str) -> Result<u8, String> {
    match state.to_ascii_lowercase().as_str() {
        "smart" | "balanced" => Ok(0),
        "performance" => Ok(1),
        "hunter" => Ok(3),
        _ => Err(format!("Unknown performance state: {state}")),
    }
}

pub fn sync_from_bios() -> Option<String> {
    if !win32::is_elevated() {
        return None;
    }
    match bios::run(bios::command(GROUP, READ_CMD, &[])) {
        Ok(reply) => {
            let state = bios::byte(&reply, 1).and_then(decode_state)?;
            let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Performance.Supported", Some(true));
            store_state(state, false);
            // Seed Performance.AcMode once on first discovery if absent and AC is high-power
            if registry::read_hkcu_string(H_SUPER_KEY, "Performance.AcMode").is_none()
                && (win32::get_power_state().plugged_in || state != "Smart")
            {
                let _ = registry::write_hkcu_string(H_SUPER_KEY, "Performance.AcMode", Some(state));
            }
            Some(state.to_string())
        }
        Err(BiosError::Refused(_, _)) => {
            let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Performance.Supported", Some(false));
            None
        }
        Err(_) => None,
    }
}

pub fn set_state(state: &str) -> Result<(), String> {
    set_state_inner(state, true)
}

pub fn set_state_ephemeral(state: &str) -> Result<(), String> {
    set_state_inner(state, false)
}

fn set_state_inner(state: &str, update_ac_pref: bool) -> Result<(), String> {
    let code = encode_state(state)?;
    if code == 1 || code == 3 {
        check_boost_power_eligibility()?;
    }
    bios::run(bios::command(GROUP, SET_CMD, &[code])).map_err(|e| e.to_string())?;
    if let Some(canonical) = decode_state(code) {
        store_state(canonical, update_ac_pref);
    }
    Ok(())
}

/// Checks AC & battery >= 20% before enabling Performance or Hunter mode.
pub fn check_boost_power_eligibility() -> Result<(), String> {
    let ps = win32::get_power_state();
    if !ps.plugged_in {
        return Err("未接通交流电源，无法开启高能/狂战模式，请连接电源适配器".into());
    }
    if let Some(pct) = ps.percent {
        if pct < 20 {
            return Err(format!(
                "电池电量低于 20%（当前 {pct}%），请充电至 20% 及以上后再开启高能/狂战模式"
            ));
        }
    }
    Ok(())
}

/// Returns the saved/synced Hunter gear in 1..=5 (default 3 = 均衡/高阶).
pub fn current_hunter_gear() -> u8 {
    if let Some(g) = registry::read_hkcu_dword(H_SUPER_KEY, "Performance.HunterGear") {
        if (1..=5).contains(&g) {
            return g as u8;
        }
    }
    if let Some(idx) = registry::read_hkcu_dword(HONOR_PERF_KEY, "UserFanIndex") {
        if idx <= 4 {
            return (idx as u8) + 1;
        }
    }
    3
}

/// Sets Hunter mode gear in 1..=5 (maps to hardware SPPM index 0..=4 via WMI 0x07 0x0D).
pub fn set_hunter_gear(gear_1_to_5: u8) -> Result<u8, String> {
    set_hunter_gear_inner(gear_1_to_5, true)
}

/// Sets Hunter mode gear temporarily without altering saved AC preference or user default gear.
pub fn set_hunter_gear_ephemeral(gear_1_to_5: u8) -> Result<u8, String> {
    set_hunter_gear_inner(gear_1_to_5, false)
}

fn set_hunter_gear_inner(gear_1_to_5: u8, update_ac_pref: bool) -> Result<u8, String> {
    if !(1..=5).contains(&gear_1_to_5) {
        return Err(format!("无效的狂战档位: {gear_1_to_5}（需 1..=5）"));
    }
    check_boost_power_eligibility()?;
    if current_stored_state() != "Hunter" {
        set_state_inner("Hunter", update_ac_pref)?;
    } else if update_ac_pref {
        let _ = registry::write_hkcu_string(H_SUPER_KEY, "Performance.AcMode", Some("Hunter"));
    }
    let sppm_index = gear_1_to_5 - 1;
    bios::run(bios::command(SPPM_GROUP, SPPM_GEAR_CMD, &[sppm_index]))
        .map_err(|e| e.to_string())?;
    if update_ac_pref {
        let _ = registry::write_hkcu_dword(
            H_SUPER_KEY,
            "Performance.HunterGear",
            Some(u32::from(gear_1_to_5)),
        );
        let _ = registry::write_hkcu_dword(
            HONOR_PERF_KEY,
            "UserFanIndex",
            Some(u32::from(sppm_index)),
        );
    }
    Ok(gear_1_to_5)
}

pub fn hunter_gear_label(gear_1_to_5: u8) -> &'static str {
    match gear_1_to_5 {
        1 => "静音",
        2 => "凉爽",
        3 => "均衡",
        4 => "激进",
        5 => "满血",
        _ => "均衡",
    }
}

pub fn store_state(state: &str, update_ac_pref: bool) {
    let is_hunter = state == "Hunter";
    let is_perf = state == "Performance";
    if is_hunter {
        let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Performance.HunterSupported", Some(true));
    }
    let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Performance.Hunter", if is_hunter { Some(true) } else { None });
    let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Performance.Active", Some(is_perf));
    if update_ac_pref {
        let _ = registry::write_hkcu_string(H_SUPER_KEY, "Performance.AcMode", Some(state));
    }
}

pub fn store_known_state(state: &str) {
    store_state(state, false);
}

pub fn should_restore_on_ac() -> bool {
    registry::read_hkcu_flag(H_SUPER_KEY, "Performance.RestoreOnAc").unwrap_or(true)
}

pub fn set_restore_on_ac(enabled: bool) -> Result<(), String> {
    registry::write_hkcu_flag(H_SUPER_KEY, "Performance.RestoreOnAc", Some(enabled))
}

pub fn preferred_ac_mode() -> String {
    if let Some(saved) = registry::read_hkcu_string(H_SUPER_KEY, "Performance.AcMode") {
        if let Ok(code) = encode_state(&saved) {
            if let Some(canonical) = decode_state(code) {
                return canonical.to_string();
            }
        }
    }
    current_stored_state()
}

/// Restores the user's preferred AC performance mode (and Hunter gear) when AC power is active.
/// Returns `Some(("Performance" | "Hunter", gear))` if BIOS mode was changed back on AC.
pub fn restore_ac_preference_if_needed() -> Option<(&'static str, Option<u8>)> {
    restore_ac_preference_inner(false)
}

/// Forces re-application of the saved AC performance mode (and Hunter SPPM gear) at cold boot
/// or sleep resume, with short retries while WMI/EC initializes.
pub fn restore_ac_preference_on_boot_or_resume() -> Option<(&'static str, Option<u8>)> {
    for attempt in 0..3 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(400));
        }
        if !should_restore_on_ac() || !win32::is_elevated() {
            return None;
        }
        let wanted = preferred_ac_mode();
        if wanted == "Smart" || check_boost_power_eligibility().is_err() {
            let _ = sync_from_bios();
            return None;
        }
        if let res @ Some(_) = restore_ac_preference_inner(true) {
            return res;
        }
        if wanted == "Hunter" && !is_hunter_supported() {
            return None;
        }
    }
    let _ = sync_from_bios();
    None
}

fn restore_ac_preference_inner(force_apply: bool) -> Option<(&'static str, Option<u8>)> {
    if !should_restore_on_ac() || !win32::is_elevated() {
        return None;
    }
    let wanted = preferred_ac_mode();
    if wanted == "Smart" {
        return None;
    }
    if check_boost_power_eligibility().is_err() {
        return None;
    }
    let hw_now = sync_from_bios();
    if !force_apply && hw_now.as_deref() == Some(wanted.as_str()) {
        return None;
    }
    match wanted.as_str() {
        "Hunter" if is_hunter_supported() => {
            if set_state_inner("Hunter", false).is_ok() {
                let gear = current_hunter_gear();
                let _ = set_hunter_gear_inner(gear, false);
                logger::info(&format!(
                    "Applied AC performance mode Hunter gear {gear} (force={force_apply}, prev_hw={hw_now:?})"
                ));
                return Some(("Hunter", Some(gear)));
            }
        }
        "Performance" => {
            if set_state_inner("Performance", false).is_ok() {
                logger::info(&format!(
                    "Applied AC performance mode Performance (force={force_apply}, prev_hw={hw_now:?})"
                ));
                return Some(("Performance", None));
            }
        }
        _ => {}
    }
    None
}

/// Synchronizes BIOS performance mode on AC/DC transitions without forgetting AC preference.
pub fn handle_power_source_change(plugged_in: bool) -> Option<(&'static str, Option<u8>)> {
    note_power_transition(plugged_in);
    if plugged_in {
        restore_ac_preference_if_needed()
    } else {
        // On battery: EC drops to Smart; sync live readout only so Performance.AcMode stays intact.
        let _ = sync_from_bios();
        None
    }
}

/// Returns true if this laptop supports the 3rd "Hunter" Fn+P mode (models with MUX dGPU
/// or models where BIOS/WMI has reported Hunter mode).
pub fn is_hunter_supported() -> bool {
    if registry::read_hkcu_flag(H_SUPER_KEY, "Performance.HunterSupported").unwrap_or(false)
        || current_stored_state() == "Hunter"
    {
        return true;
    }
    crate::features::gpu_mux::is_supported()
}

pub fn current_stored_state() -> String {
    if registry::read_hkcu_flag(H_SUPER_KEY, "Performance.Hunter").unwrap_or(false) {
        "Hunter".into()
    } else if registry::read_hkcu_flag(H_SUPER_KEY, "Performance.Active").unwrap_or(false) {
        "Performance".into()
    } else {
        "Smart".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_decodes_all_performance_states() {
        assert_eq!(encode_state("Smart").unwrap(), 0);
        assert_eq!(encode_state("balanced").unwrap(), 0);
        assert_eq!(encode_state("Performance").unwrap(), 1);
        assert_eq!(encode_state("HUNTER").unwrap(), 3);
        assert!(encode_state("Turbo").is_err());
        assert!(encode_state("").is_err());

        assert_eq!(decode_state(0), Some("Smart"));
        assert_eq!(decode_state(1), Some("Performance"));
        assert_eq!(decode_state(2), None);
        assert_eq!(decode_state(3), Some("Hunter"));
        assert_eq!(decode_state(255), None);
    }
}
