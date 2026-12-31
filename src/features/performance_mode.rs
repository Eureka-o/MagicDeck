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
static LAST_EPHEMERAL_WRITE: std::sync::Mutex<Option<(String, std::time::Instant)>> =
    std::sync::Mutex::new(None);

fn is_recent_ephemeral_mode_match(
    last: Option<&(String, std::time::Instant)>,
    mode: &str,
    now: std::time::Instant,
) -> bool {
    last.is_some_and(|(m, at)| {
        m.eq_ignore_ascii_case(mode)
            && now.saturating_duration_since(*at) <= std::time::Duration::from_millis(1500)
    })
}

pub fn is_recent_ephemeral_mode_write(mode: &str) -> bool {
    let guard = LAST_EPHEMERAL_WRITE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    is_recent_ephemeral_mode_match(guard.as_ref(), mode, std::time::Instant::now())
}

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

/// A non-mutating BIOS query. The tray cache and AC preference are not live values.
pub(crate) fn read_live_mode() -> Option<String> {
    if !win32::is_elevated() {
        return None;
    }
    let reply = bios::run(bios::command(GROUP, READ_CMD, &[])).ok()?;
    bios::byte(&reply, 1)
        .and_then(decode_state)
        .map(str::to_owned)
}

fn performance_lock() -> Result<crate::native::named_mutex::Guard, String> {
    crate::native::named_mutex::Guard::acquire(r"Local\MagicDeckPerformance", 15_000)
}

pub(crate) fn write_game_mode(expected: &str, mode: &str) -> Result<(), String> {
    let _lock = performance_lock()?;
    if read_live_mode().as_deref() != Some(expected) {
        return Err("Performance mode unavailable or changed".into());
    }
    set_state_inner(mode, false)?;
    // Let the HONOR EC finish switching into Hunter before a follow-up SPPM 07/0D gear write.
    if mode == "Hunter" && expected != "Hunter" {
        std::thread::sleep(std::time::Duration::from_millis(180));
    }
    Ok(())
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
    let _lock = performance_lock()?;
    let code = encode_state(state)?;
    if code == 1 || code == 3 {
        check_boost_power_eligibility()?;
    }
    let canonical = decode_state(code);
    let prev_ephemeral = if !update_ac_pref {
        canonical.map(|name| {
            let mut guard = LAST_EPHEMERAL_WRITE
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let prev = guard.clone();
            *guard = Some((name.to_string(), std::time::Instant::now()));
            prev
        })
    } else {
        None
    };
    if let Err(e) = bios::run(bios::command(GROUP, SET_CMD, &[code])) {
        if let Some(prev) = prev_ephemeral {
            *LAST_EPHEMERAL_WRITE
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = prev;
        }
        return Err(e.to_string());
    }
    if let Some(canonical) = canonical {
        if !update_ac_pref {
            *LAST_EPHEMERAL_WRITE
                .lock()
                .unwrap_or_else(|e| e.into_inner()) =
                Some((canonical.to_string(), std::time::Instant::now()));
        }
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

// SPPM 07/0D is write-only in this backend. The saved preference is an intent,
// never a BIOS read. Track confirmed temporary commands separately and invalidate
// them on a UI write (including a repeated value) or an OEM preference change.
const HUNTER_COMMAND: &str = "Performance.LastHunterCommand";
const HUNTER_REVISION: &str = "Performance.HunterRevision";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct HunterControl {
    pub gear: u8,
    revision: u32,
    saved: Option<u32>,
    vendor: Option<u32>,
}

impl HunterControl {
    pub(crate) fn with_gear(&self, gear: u8) -> Self {
        Self {
            gear,
            ..self.clone()
        }
    }

    fn same_intent(&self, other: &Self) -> bool {
        self.revision == other.revision && self.saved == other.saved && self.vendor == other.vendor
    }
}

fn hunter_intent() -> Option<HunterControl> {
    let saved = registry::read_hkcu_dword_checked(H_SUPER_KEY, "Performance.HunterGear").ok()?;
    let vendor = registry::read_hkcu_dword_checked(HONOR_PERF_KEY, "UserFanIndex").ok()?;
    let revision = registry::read_hkcu_dword_checked(H_SUPER_KEY, HUNTER_REVISION)
        .ok()?
        .unwrap_or(0);
    let gear = saved
        .filter(|v| (1..=5).contains(v))
        .or_else(|| vendor.filter(|i| *i < 5).map(|i| i + 1))?;
    Some(HunterControl {
        gear: gear as u8,
        revision,
        saved,
        vendor,
    })
}

pub(crate) fn read_hunter_control() -> Option<HunterControl> {
    let _lock = performance_lock().ok()?;
    if read_live_mode().as_deref() != Some("Hunter") {
        return None;
    }
    let intent = hunter_intent()?;
    let Some(raw) = registry::read_hkcu_string_checked(H_SUPER_KEY, HUNTER_COMMAND).ok()? else {
        return Some(intent);
    };
    // An interrupted or timed-out command has no reliable completion evidence.
    let last: HunterControl = serde_json::from_str(&raw).ok()?;
    if !last.same_intent(&intent) {
        return Some(intent);
    }
    (1..=5).contains(&last.gear).then_some(last)
}

pub(crate) fn write_game_gear(
    expected: &HunterControl,
    next: &HunterControl,
) -> Result<(), String> {
    let _lock = performance_lock()?;
    if !expected.same_intent(next) || read_hunter_control().as_ref() != Some(expected) {
        return Err("Hunter command no longer belongs to the game".into());
    }
    set_hunter_gear_inner(next.gear, false).map(|_| ())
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
    let _lock = performance_lock()?;
    check_boost_power_eligibility()?;
    if read_live_mode().as_deref() != Some("Hunter") {
        if !update_ac_pref {
            return Err("Cannot verify live Hunter mode".into());
        }
        set_state_inner("Hunter", true)?;
    } else if update_ac_pref {
        registry::write_hkcu_string(H_SUPER_KEY, "Performance.AcMode", Some("Hunter"))?;
    }
    let prior = registry::read_hkcu_string_checked(H_SUPER_KEY, HUNTER_COMMAND)?;
    let intent = hunter_intent();
    if update_ac_pref {
        let rev = registry::read_hkcu_dword_checked(H_SUPER_KEY, HUNTER_REVISION)?.unwrap_or(0);
        registry::write_hkcu_dword(H_SUPER_KEY, HUNTER_REVISION, Some(rev.wrapping_add(1)))?;
    }
    registry::write_hkcu_string(H_SUPER_KEY, HUNTER_COMMAND, Some("pending"))?;
    let sppm_index = gear_1_to_5 - 1;
    if let Err(e) = bios::run(bios::command(SPPM_GROUP, SPPM_GEAR_CMD, &[sppm_index])) {
        let message = e.to_string();
        if !crate::native::wmi::is_result_unknown(&message) {
            registry::write_hkcu_string(H_SUPER_KEY, HUNTER_COMMAND, prior.as_deref())?;
        }
        return Err(message);
    }
    if update_ac_pref {
        registry::write_hkcu_dword(
            H_SUPER_KEY,
            "Performance.HunterGear",
            Some(gear_1_to_5.into()),
        )?;
        registry::write_hkcu_dword(HONOR_PERF_KEY, "UserFanIndex", Some(sppm_index.into()))?;
        registry::write_hkcu_string(H_SUPER_KEY, HUNTER_COMMAND, None)?;
    } else if let Some(intent) = intent {
        let raw =
            serde_json::to_string(&intent.with_gear(gear_1_to_5)).map_err(|e| e.to_string())?;
        registry::write_hkcu_string(H_SUPER_KEY, HUNTER_COMMAND, Some(&raw))?;
    } else {
        registry::write_hkcu_string(H_SUPER_KEY, HUNTER_COMMAND, None)?;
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
    let _ = registry::write_hkcu_flag(
        H_SUPER_KEY,
        "Performance.Hunter",
        if is_hunter { Some(true) } else { None },
    );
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
        "Hunter" if is_hunter_supported() => match set_state_inner("Hunter", false) {
            Ok(()) => {
                if hw_now.as_deref() != Some("Hunter") {
                    std::thread::sleep(std::time::Duration::from_millis(180));
                }
                let gear = current_hunter_gear();
                if let Err(e) = set_hunter_gear_inner(gear, false) {
                    logger::warn(&format!("Failed to restore Hunter gear {gear}: {e}"));
                }
                logger::info(&format!(
                    "Applied AC performance mode Hunter gear {gear} (force={force_apply}, prev_hw={hw_now:?})"
                ));
                return Some(("Hunter", Some(gear)));
            }
            Err(e) => {
                logger::warn(&format!("Failed to restore AC performance mode Hunter: {e}"));
            }
        },
        "Performance" => match set_state_inner("Performance", false) {
            Ok(()) => {
                logger::info(&format!(
                    "Applied AC performance mode Performance (force={force_apply}, prev_hw={hw_now:?})"
                ));
                return Some(("Performance", None));
            }
            Err(e) => {
                logger::warn(&format!(
                    "Failed to restore AC performance mode Performance: {e}"
                ));
            }
        },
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
    fn hunter_temporary_and_user_changes_have_distinct_ownership() {
        let a = HunterControl {
            gear: 3,
            revision: 1,
            saved: Some(3),
            vendor: Some(2),
        };
        let temporary = a.with_gear(5);
        assert!(temporary.same_intent(&a));
        assert_ne!(temporary.gear, a.gear);
        assert!(!temporary.same_intent(&HunterControl {
            revision: 2,
            ..a.clone()
        }));
        assert!(!temporary.same_intent(&HunterControl {
            vendor: Some(3),
            ..a
        }));
    }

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

    #[test]
    fn matches_recent_ephemeral_mode_writes_within_window() {
        let base = std::time::Instant::now();
        let entry = ("Hunter".to_string(), base);
        assert!(is_recent_ephemeral_mode_match(
            Some(&entry),
            "hunter",
            base + std::time::Duration::from_millis(1500)
        ));
        assert!(!is_recent_ephemeral_mode_match(
            Some(&entry),
            "hunter",
            base + std::time::Duration::from_millis(1501)
        ));
        assert!(!is_recent_ephemeral_mode_match(
            Some(&entry),
            "Performance",
            base + std::time::Duration::from_millis(100)
        ));
        assert!(!is_recent_ephemeral_mode_match(None, "Hunter", base));
        assert!(!is_recent_ephemeral_mode_write(""));
    }
}
