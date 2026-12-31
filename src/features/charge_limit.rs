use crate::hardware::bios;
use crate::hardware::privileged::{self, PrivilegedOutcome};
use crate::native::registry::{self, H_SUPER_KEY};
use crate::native::named_mutex::Guard as NamedMutex;
use std::collections::VecDeque;
use std::sync::Mutex;

type ChargeJob = Box<dyn FnOnce() + Send>;

/// Submit on the UI thread, before spawning anything. A thread per click racing
/// to acquire a lock would serialize the writes but could reverse their order.
pub(crate) fn enqueue_charge(job: impl FnOnce() + Send + 'static) -> bool {
    static JOBS: Mutex<Option<VecDeque<ChargeJob>>> = Mutex::new(None);
    let mut jobs = JOBS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(queue) = jobs.as_mut() {
        queue.push_back(Box::new(job));
        return true;
    }
    if !crate::native::win32::spawn_bg("md-charge", || loop {
        let next = {
            let mut jobs = JOBS.lock().unwrap_or_else(|e| e.into_inner());
            match jobs.as_mut().and_then(VecDeque::pop_front) {
                Some(job) => job,
                None => {
                    *jobs = None;
                    return;
                }
            }
        };
        next();
    }) {
        return false;
    }
    jobs.get_or_insert_with(VecDeque::new).push_back(Box::new(job));
    true
}

// Tray, window and startup run in separate processes. A transaction owns the
// recovery record through commit. The --set-charge-limit child takes ONLY the
// EC lock, so its waiting parent can safely retain the transaction lock.
pub(crate) fn charge_transaction() -> Result<NamedMutex, String> {
    NamedMutex::acquire(r"Global\MagicDeck_ChargeLimit", 30_000)
}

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
    static SUPPORTED: Mutex<Option<bool>> = Mutex::new(None);
    if !crate::native::win32::is_elevated() {
        let sup = registry::read_hkcu_flag(H_SUPER_KEY, "Charge.TurboSupported").unwrap_or(false);
        let en = registry::read_hkcu_flag(H_SUPER_KEY, "Charge.Turbo").unwrap_or(false);
        return (sup, en);
    }
    if let Ok(g) = SUPPORTED.lock() {
        if *g == Some(false) {
            return (false, false);
        }
    }
    match bios::run(CHARGE_TURBO_READ_CMD) {
        Ok(reply) => match decode_charge_turbo(&reply) {
            Some(en) => {
                if let Ok(mut g) = SUPPORTED.lock() {
                    *g = Some(true);
                }
                let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Charge.TurboSupported", Some(true));
                let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Charge.Turbo", Some(en));
                (true, en)
            }
            None => {
                // Unknown or short reply: do not permanently poison support cache.
                let sup =
                    registry::read_hkcu_flag(H_SUPER_KEY, "Charge.TurboSupported").unwrap_or(false);
                let en = registry::read_hkcu_flag(H_SUPER_KEY, "Charge.Turbo").unwrap_or(false);
                (sup, en)
            }
        },
        Err(bios::BiosError::Refused(_, _)) => {
            if let Ok(mut g) = SUPPORTED.lock() {
                *g = Some(false);
            }
            let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Charge.TurboSupported", Some(false));
            (false, false)
        }
        Err(_) => {
            // Transient WMI error: leave support cache unset so a later call retries.
            let sup =
                registry::read_hkcu_flag(H_SUPER_KEY, "Charge.TurboSupported").unwrap_or(false);
            let en = registry::read_hkcu_flag(H_SUPER_KEY, "Charge.Turbo").unwrap_or(false);
            (sup, en)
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

pub const CUSTOM_PROFILE_ID: &str = "custom_1";
pub const MAX_CUSTOM_PROFILES: usize = 6;
const CUSTOM_PROFILE_ID_KEY: &str = "Charge.CustomProfileId";
const CUSTOM_PROFILE_NAME_KEY: &str = "Charge.CustomProfileName";
const CUSTOM_START_KEY: &str = "Charge.CustomStart";
const CUSTOM_END_KEY: &str = "Charge.CustomEnd";
const CUSTOM_PROFILES_JSON_KEY: &str = "Charge.CustomProfilesJson";
const CUSTOM_MIGRATED_KEY: &str = "Charge.CustomProfileV2";
const CUSTOM_LEGACY_BACKUP_KEY: &str = "Charge.CustomLegacyBackup";
const SELECTED_ID_KEY: &str = "Charge.SelectedId";
const ONCE_PREV_ID_KEY: &str = "Charge.OncePrevId";
const ONCE_PREV_CHOSEN_KEY: &str = "Charge.OncePrevChosen";
const ONCE_PENDING_KEY: &str = "Charge.OncePending";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomChargeProfile {
    pub id: String,
    pub name: String,
    pub start: u8,
    pub end: u8,
}

pub fn validate_profile_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err("方案名称不能为空".into());
    }
    if name.chars().count() > 32 {
        return Err("方案名称不能超过 32 个字符".into());
    }
    let lower = name.to_lowercase();
    if matches!(
        lower.as_str(),
        "家用" | "办公" | "差旅" | "不限制" | "不限" | "home" | "office" | "travel" | "off"
            | "单次满充" | "单次充满" | "单次充满至 100%" | "单次充满至100%"
    ) {
        return Err("方案名称不能与内置方案重名".into());
    }
    Ok(name.to_string())
}

/// Pure migration rule: prefer a valid custom range in `Charge.Chosen`, else
/// real existing valid `Charge.CustomStart`/`CustomEnd`. Never fabricates 50–80%.
pub fn migrate_legacy_custom_profile(
    chosen: Option<&str>,
    start_opt: Option<u32>,
    end_opt: Option<u32>,
) -> (Option<CustomChargeProfile>, Option<String>, bool) {
    let chosen_range = chosen.and_then(parse_custom_preset);
    let stored_range = match (start_opt, end_opt) {
        (Some(s), Some(e)) => u8::try_from(s)
            .ok()
            .zip(u8::try_from(e).ok())
            .and_then(|(s, e)| validate_custom_range(s, e).ok()),
        _ => None,
    };
    let backup = match (chosen_range, stored_range) {
        (Some((cs, ce)), Some((ss, se))) if (cs, ce) != (ss, se) => {
            Some(format!("chosen=Custom:{cs}-{ce};stored={ss}-{se}"))
        }
        _ => None,
    };
    let picked = chosen_range.or(stored_range);
    let profile = picked.map(|(start, end)| CustomChargeProfile {
        id: CUSTOM_PROFILE_ID.to_string(),
        name: "我的方案".to_string(),
        start,
        end,
    });
    (profile, backup, chosen_range.is_some())
}

pub fn resolve_selected_id(
    selected_id: Option<&str>,
    chosen: Option<&str>,
    current: Option<&str>,
    custom_profile_id: Option<&str>,
) -> Option<String> {
    if let Some(id) = selected_id.map(str::trim).filter(|s| !s.is_empty()) {
        if custom_profile_id.is_some_and(|cid| cid == id) {
            return Some(id.to_string());
        }
        if matches!(id, "Home" | "Office" | "Travel" | "Off") {
            return Some(id.to_string());
        }
    }
    let raw = current.or(chosen).map(str::trim).unwrap_or("");
    match raw {
        "Home" | "Office" | "Travel" | "Off" => Some(raw.to_string()),
        v if v.starts_with("Custom:") => custom_profile_id.map(str::to_string),
        _ => None,
    }
}

pub fn resolve_selected_id_in(
    selected_id: Option<&str>,
    chosen: Option<&str>,
    current: Option<&str>,
    profiles: &[CustomChargeProfile],
) -> Option<String> {
    if let Some(id) = selected_id.map(str::trim).filter(|s| !s.is_empty()) {
        if profiles.iter().any(|p| p.id == id) {
            return Some(id.to_string());
        }
        if matches!(id, "Home" | "Office" | "Travel" | "Off") {
            return Some(id.to_string());
        }
    }
    let raw = current.or(chosen).map(str::trim).unwrap_or("");
    match raw {
        "Home" | "Office" | "Travel" | "Off" => Some(raw.to_string()),
        v if v.starts_with("Custom:") => {
            if let Some((s, e)) = parse_custom_preset(v) {
                if let Some(matched) = profiles.iter().find(|p| p.start == s && p.end == e) {
                    return Some(matched.id.clone());
                }
            }
            profiles.first().map(|p| p.id.clone())
        }
        _ => None,
    }
}

pub fn expected_range_for_selection(
    selected_id: Option<&str>,
    custom: Option<&CustomChargeProfile>,
) -> Option<(u8, u8)> {
    match selected_id? {
        "Home" => Some((40, 70)),
        "Office" => Some((70, 90)),
        "Travel" => Some((95, 100)),
        "Off" => Some((0, 100)),
        id => custom.filter(|p| p.id == id).map(|p| (p.start, p.end)),
    }
}

pub fn expected_range_for_selection_in(
    selected_id: Option<&str>,
    profiles: &[CustomChargeProfile],
) -> Option<(u8, u8)> {
    match selected_id? {
        "Home" => Some((40, 70)),
        "Office" => Some((70, 90)),
        "Travel" => Some((95, 100)),
        "Off" => Some((0, 100)),
        id => profiles
            .iter()
            .find(|p| p.id == id)
            .map(|p| (p.start, p.end)),
    }
}

fn sanitize_profile_list(raw: Vec<CustomChargeProfile>) -> Vec<CustomChargeProfile> {
    let mut out: Vec<CustomChargeProfile> = Vec::new();
    for p in raw {
        if out.len() >= MAX_CUSTOM_PROFILES {
            break;
        }
        let id = p.id.trim().to_string();
        if id.is_empty() || out.iter().any(|e| e.id == id) {
            continue;
        }
        let Ok(name) = validate_profile_name(&p.name) else {
            continue;
        };
        let Ok((start, end)) = validate_custom_range(p.start, p.end) else {
            continue;
        };
        out.push(CustomChargeProfile { id, name, start, end });
    }
    out
}

fn sync_legacy_custom_keys(profiles: &[CustomChargeProfile]) {
    let sel_id = registry::read_hkcu_string(H_SUPER_KEY, SELECTED_ID_KEY);
    let primary = sel_id
        .as_deref()
        .and_then(|id| profiles.iter().find(|p| p.id == id))
        .or_else(|| profiles.first());
    if let Some(p) = primary {
        let _ = registry::write_hkcu_string(H_SUPER_KEY, CUSTOM_PROFILE_ID_KEY, Some(&p.id));
        let _ = registry::write_hkcu_string(H_SUPER_KEY, CUSTOM_PROFILE_NAME_KEY, Some(&p.name));
        let _ = registry::write_hkcu_dword(H_SUPER_KEY, CUSTOM_START_KEY, Some(u32::from(p.start)));
        let _ = registry::write_hkcu_dword(H_SUPER_KEY, CUSTOM_END_KEY, Some(u32::from(p.end)));
    } else {
        let _ = registry::write_hkcu_string(H_SUPER_KEY, CUSTOM_PROFILE_ID_KEY, None);
        let _ = registry::write_hkcu_string(H_SUPER_KEY, CUSTOM_PROFILE_NAME_KEY, None);
        let _ = registry::write_hkcu_dword(H_SUPER_KEY, CUSTOM_START_KEY, None);
        let _ = registry::write_hkcu_dword(H_SUPER_KEY, CUSTOM_END_KEY, None);
    }
    let _ = registry::write_hkcu_dword(H_SUPER_KEY, CUSTOM_MIGRATED_KEY, Some(1));
}

fn write_custom_profiles(profiles: &[CustomChargeProfile]) -> Result<(), String> {
    let json = serde_json::to_string(profiles)
        .map_err(|e| format!("序列化自定义充电方案失败: {e}"))?;
    registry::write_hkcu_string(H_SUPER_KEY, CUSTOM_PROFILES_JSON_KEY, Some(&json))?;
    sync_legacy_custom_keys(profiles);
    Ok(())
}

fn next_custom_profile_id(profiles: &[CustomChargeProfile]) -> String {
    for idx in 1..=32u32 {
        let candidate = format!("custom_{idx}");
        if !profiles.iter().any(|p| p.id == candidate) {
            return candidate;
        }
    }
    format!("custom_{}", profiles.len() + 1)
}

fn apply_upsert_profile(
    profiles: &mut Vec<CustomChargeProfile>,
    edit_id: Option<&str>,
    name: &str,
    start: u8,
    end: u8,
) -> Result<CustomChargeProfile, String> {
    let clean_name = validate_profile_name(name)?;
    let (s, e) = validate_custom_range(start, end)?;
    let clean_lower = clean_name.to_lowercase();
    let target_id = edit_id.map(str::trim).filter(|id| !id.is_empty());
    if profiles.iter().any(|p| {
        p.name.trim().to_lowercase() == clean_lower && target_id != Some(p.id.as_str())
    }) {
        return Err("已存在同名的自定义充电方案".into());
    }
    if let Some(id) = target_id {
        if let Some(existing) = profiles.iter_mut().find(|p| p.id == id) {
            existing.name = clean_name;
            existing.start = s;
            existing.end = e;
            return Ok(existing.clone());
        }
    }
    if profiles.len() >= MAX_CUSTOM_PROFILES {
        return Err(format!("最多支持保存 {MAX_CUSTOM_PROFILES} 个自定义充电方案"));
    }
    let id = target_id
        .map(str::to_string)
        .unwrap_or_else(|| next_custom_profile_id(profiles));
    let created = CustomChargeProfile {
        id,
        name: clean_name,
        start: s,
        end: e,
    };
    profiles.push(created.clone());
    Ok(created)
}

pub fn list_custom_profiles() -> Vec<CustomChargeProfile> {
    if let Some(raw) = registry::read_hkcu_string(H_SUPER_KEY, CUSTOM_PROFILES_JSON_KEY) {
        if let Ok(parsed) = serde_json::from_str::<Vec<CustomChargeProfile>>(&raw) {
            return sanitize_profile_list(parsed);
        }
    }
    read_custom_profile().into_iter().collect()
}

pub fn find_custom_profile(id: &str) -> Option<CustomChargeProfile> {
    list_custom_profiles().into_iter().find(|p| p.id == id)
}

pub fn upsert_custom_profile(
    edit_id: Option<&str>,
    name: &str,
    start: u8,
    end: u8,
) -> Result<CustomChargeProfile, String> {
    let _transaction = charge_transaction()?;
    let mut profiles = list_custom_profiles();
    let saved = apply_upsert_profile(&mut profiles, edit_id, name, start, end)?;
    write_custom_profiles(&profiles)?;
    Ok(saved)
}

/// Removes a custom charge profile by ID. Returns `Ok(true)` if the deleted profile was selected.
pub fn delete_custom_profile(id: &str) -> Result<bool, String> {
    let _transaction = charge_transaction()?;
    let mut profiles = list_custom_profiles();
    let before = profiles.len();
    profiles.retain(|p| p.id != id);
    if profiles.len() == before {
        return Err("未找到要删除的自定义充电方案".into());
    }
    let was_selected = selected_profile_id().as_deref() == Some(id);
    if was_selected {
        // Keep the selected profile if the replacement is refused or unconfirmed.
        select_preset("Home")?;
    }
    write_custom_profiles(&profiles)?;
    Ok(was_selected)
}

pub fn read_custom_profile() -> Option<CustomChargeProfile> {
    let migrated = registry::read_hkcu_dword(H_SUPER_KEY, CUSTOM_MIGRATED_KEY).unwrap_or(0) == 1;
    let existing_name = registry::read_hkcu_string(H_SUPER_KEY, CUSTOM_PROFILE_NAME_KEY);
    if let Some(name) = existing_name.filter(|s| !s.trim().is_empty()) {
        let s = registry::read_hkcu_dword(H_SUPER_KEY, CUSTOM_START_KEY)
            .and_then(|v| u8::try_from(v).ok())?;
        let e = registry::read_hkcu_dword(H_SUPER_KEY, CUSTOM_END_KEY)
            .and_then(|v| u8::try_from(v).ok())?;
        let (s, e) = validate_custom_range(s, e).ok()?;
        let id = registry::read_hkcu_string(H_SUPER_KEY, CUSTOM_PROFILE_ID_KEY)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| CUSTOM_PROFILE_ID.to_string());
        if !migrated {
            let _ = registry::write_hkcu_dword(H_SUPER_KEY, CUSTOM_MIGRATED_KEY, Some(1));
        }
        return Some(CustomChargeProfile { id, name, start: s, end: e });
    }
    if migrated {
        return None;
    }
    let chosen = registry::read_hkcu_string(H_SUPER_KEY, "Charge.Chosen");
    let start_opt = registry::read_hkcu_dword(H_SUPER_KEY, CUSTOM_START_KEY);
    let end_opt = registry::read_hkcu_dword(H_SUPER_KEY, CUSTOM_END_KEY);
    let (profile, backup, chosen_was_custom) =
        migrate_legacy_custom_profile(chosen.as_deref(), start_opt, end_opt);
    if let Some(bak) = backup {
        let _ = registry::write_hkcu_string(H_SUPER_KEY, CUSTOM_LEGACY_BACKUP_KEY, Some(&bak));
    }
    if let Some(ref p) = profile {
        let _ = registry::write_hkcu_string(H_SUPER_KEY, CUSTOM_PROFILE_ID_KEY, Some(&p.id));
        let _ = registry::write_hkcu_string(H_SUPER_KEY, CUSTOM_PROFILE_NAME_KEY, Some(&p.name));
        let _ = registry::write_hkcu_dword(H_SUPER_KEY, CUSTOM_START_KEY, Some(u32::from(p.start)));
        let _ = registry::write_hkcu_dword(H_SUPER_KEY, CUSTOM_END_KEY, Some(u32::from(p.end)));
        if chosen_was_custom {
            let _ = registry::write_hkcu_string(H_SUPER_KEY, SELECTED_ID_KEY, Some(&p.id));
        } else if let Some(b) = chosen.as_deref().filter(|v| matches!(*v, "Home" | "Office" | "Travel" | "Off")) {
            let _ = registry::write_hkcu_string(H_SUPER_KEY, SELECTED_ID_KEY, Some(b));
        }
    }
    let _ = registry::write_hkcu_dword(H_SUPER_KEY, CUSTOM_MIGRATED_KEY, Some(1));
    profile
}

pub fn save_custom_profile(name: &str, start: u8, end: u8) -> Result<CustomChargeProfile, String> {
    let id = registry::read_hkcu_string(H_SUPER_KEY, CUSTOM_PROFILE_ID_KEY)
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| CUSTOM_PROFILE_ID.to_string());
    upsert_custom_profile(Some(&id), name, start, end)
}

pub fn rename_custom_profile(name: &str) -> Result<CustomChargeProfile, String> {
    let profile = read_custom_profile().ok_or_else(|| "尚未创建自定义充电方案".to_string())?;
    upsert_custom_profile(Some(&profile.id), name, profile.start, profile.end)
}

pub fn selected_profile_id() -> Option<String> {
    let profiles = list_custom_profiles();
    let sel = registry::read_hkcu_string(H_SUPER_KEY, SELECTED_ID_KEY);
    let chosen = registry::read_hkcu_string(H_SUPER_KEY, "Charge.Chosen");
    let current = registry::read_hkcu_string(H_SUPER_KEY, "Charge.Current");
    resolve_selected_id_in(sel.as_deref(), chosen.as_deref(), current.as_deref(), &profiles)
}

pub fn save_selected_preset(id: &str, control_arg: &str) -> Result<(), String> {
    let _transaction = charge_transaction()?;
    registry::write_hkcu_string(H_SUPER_KEY, SELECTED_ID_KEY, Some(id))?;
    registry::write_hkcu_string(H_SUPER_KEY, "Charge.Current", Some(control_arg))?;
    registry::write_hkcu_string(H_SUPER_KEY, "Charge.Chosen", Some(control_arg))?;
    registry::write_hkcu_flag(H_SUPER_KEY, ONCE_PENDING_KEY, None)?;
    registry::write_hkcu_flag(H_SUPER_KEY, "Charge.Once", None)?;
    registry::write_hkcu_string(H_SUPER_KEY, ONCE_PREV_ID_KEY, None)?;
    registry::write_hkcu_string(H_SUPER_KEY, ONCE_PREV_CHOSEN_KEY, None)?;
    registry::write_hkcu_flag(H_SUPER_KEY, "Charge.OnceSawCharger", None)
}

/// Manual selection, including a numeric custom range. Keep the user's
/// selection and recovery metadata in the same transaction as the EC write.
pub fn select_preset(preset: &str) -> Result<(), String> {
    let _transaction = charge_transaction()?;
    if parse_custom_preset(preset).is_none() {
        range(preset)?;
    }
    privileged::run_action("charge-limit", preset, true)?;
    save_chosen(preset)
}

pub fn apply_preset(preset: &str) -> Result<(), String> {
    let _transaction = charge_transaction()?;
    apply_preset_detailed(preset)?.confirmed()
}

pub(crate) fn apply_preset_detailed(preset: &str) -> Result<PrivilegedOutcome, String> {
    let (start, end, label) = if let Some((s, e)) = parse_custom_preset(preset) {
        (s, e, format!("Custom:{s}-{e}"))
    } else {
        let (s, e) = range(preset)?;
        (s, e, from_range(s, e).unwrap_or(preset).to_string())
    };
    let _ec = NamedMutex::acquire(r"Global\MagicDeck_ChargeEC", 30_000)?;
    let outcome = write_charge_window(
        start,
        end,
        |s, e| bios::run(bios::command(0x03, 0x10, &[s, e])).map(|_| ()),
        std::thread::sleep,
    )?;
    if outcome == PrivilegedOutcome::Applied {
        let _ = registry::write_hkcu_string(H_SUPER_KEY, "Charge.Current", Some(&label));
    }
    Ok(outcome)
}

fn write_charge_window(
    start: u8,
    end: u8,
    mut write: impl FnMut(u8, u8) -> Result<(), bios::BiosError>,
    delay: impl FnOnce(std::time::Duration),
) -> Result<PrivilegedOutcome, String> {
    let off = (start, end) == (0, 100);
    if off {
        write(0, 0).map_err(|e| e.to_string())?;
        delay(std::time::Duration::from_secs(1));
    }
    match write(start, end) {
        Ok(()) => Ok(PrivilegedOutcome::Applied),
        // Even a definite refusal here cannot undo the first successful write.
        Err(err) if off => {
            crate::maintenance::logger::warn(&format!("Charge Off after EC reset: {err}"));
            Ok(PrivilegedOutcome::Unconfirmed)
        }
        Err(err) => Err(err.to_string()),
    }
}

/// Writes validated custom bounds to EC without rewriting `Charge.SelectedId` or profile name.
pub fn apply_custom_range_raw(start: u8, end: u8) -> Result<(), String> {
    let (s, e) = validate_custom_range(start, end)?;
    apply_preset(&format!("Custom:{s}-{e}"))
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
    let _transaction = charge_transaction()?;
    let (s, e) = validate_custom_range(start, end)?;
    apply_custom_range_raw(s, e)?;
    save_chosen(&format!("Custom:{s}-{e}"))
}

pub fn apply_custom_profile(profile: &CustomChargeProfile) -> Result<(), String> {
    let _transaction = charge_transaction()?;
    validate_custom_range(profile.start, profile.end)?;
    let arg = format!("Custom:{}-{}", profile.start, profile.end);
    // Only validated numeric bounds are ever passed to the elevated helper (never the user name).
    privileged::run_action("charge-limit", &arg, true)?;
    save_selected_preset(&profile.id, &arg)?;
    let _ = registry::write_hkcu_string(H_SUPER_KEY, CUSTOM_PROFILE_ID_KEY, Some(&profile.id));
    let _ = registry::write_hkcu_string(H_SUPER_KEY, CUSTOM_PROFILE_NAME_KEY, Some(&profile.name));
    let _ = registry::write_hkcu_dword(H_SUPER_KEY, CUSTOM_START_KEY, Some(u32::from(profile.start)));
    let _ = registry::write_hkcu_dword(H_SUPER_KEY, CUSTOM_END_KEY, Some(u32::from(profile.end)));
    Ok(())
}

pub fn saved_custom_range() -> (u8, u8) {
    if let Some(p) = read_custom_profile() {
        return (p.start, p.end);
    }
    let s = registry::read_hkcu_dword(H_SUPER_KEY, CUSTOM_START_KEY)
        .and_then(|v| u8::try_from(v).ok())
        .unwrap_or(50);
    let e = registry::read_hkcu_dword(H_SUPER_KEY, CUSTOM_END_KEY)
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

pub fn save_chosen(preset: &str) -> Result<(), String> {
    let _transaction = charge_transaction()?;
    if let Some((s, e)) = parse_custom_preset(preset) {
        let label = format!("Custom:{s}-{e}");
        let id = registry::read_hkcu_string(H_SUPER_KEY, CUSTOM_PROFILE_ID_KEY)
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| CUSTOM_PROFILE_ID.to_string());
        registry::write_hkcu_dword(H_SUPER_KEY, CUSTOM_START_KEY, Some(u32::from(s)))?;
        registry::write_hkcu_dword(H_SUPER_KEY, CUSTOM_END_KEY, Some(u32::from(e)))?;
        return save_selected_preset(&id, &label);
    }
    let canonical = match preset.to_ascii_lowercase().as_str() {
        "home" => "Home",
        "office" => "Office",
        "travel" => "Travel",
        _ => "Off",
    };
    save_selected_preset(canonical, canonical)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChargeOnceRecoveryAction {
    None,
    RollbackInterruptedEnable,
    MarkSawCharger,
    RestoreAfterOfflineUnplug,
}

pub fn decide_charge_once_recovery(
    once_active: bool,
    once_pending: bool,
    saw_charger: bool,
    plugged_in: bool,
) -> ChargeOnceRecoveryAction {
    if once_pending && !once_active {
        ChargeOnceRecoveryAction::RollbackInterruptedEnable
    } else if once_active && plugged_in && !saw_charger {
        ChargeOnceRecoveryAction::MarkSawCharger
    } else if once_active && !plugged_in && saw_charger {
        ChargeOnceRecoveryAction::RestoreAfterOfflineUnplug
    } else {
        ChargeOnceRecoveryAction::None
    }
}

pub(crate) fn init_default_preset() -> Result<(), String> {
    let _transaction = charge_transaction()?;
    if registry::read_hkcu_string(H_SUPER_KEY, "Charge.Chosen").is_none()
        && !registry::read_hkcu_flag(H_SUPER_KEY, "Charge.Once").unwrap_or(false)
        && !registry::read_hkcu_flag(H_SUPER_KEY, ONCE_PENDING_KEY).unwrap_or(false)
    {
        save_chosen("Home")?;
    }
    Ok(())
}

/// Boot and resume must not replay a stale preset after a failed recovery,
/// or issue a second EC write after a successful one.
pub(crate) fn restore_on_startup(plugged_in: bool) -> Result<(), String> {
    let _transaction = charge_transaction()?;
    if !reconcile_charge_once_on_startup(plugged_in)?
        && !registry::read_hkcu_flag(H_SUPER_KEY, "Charge.Once").unwrap_or(false)
    {
        if let Some(chosen) = registry::read_hkcu_string(H_SUPER_KEY, "Charge.Chosen") {
            apply_preset(&chosen)?;
        }
    }
    Ok(())
}

pub fn reconcile_charge_once_on_startup(plugged_in: bool) -> Result<bool, String> {
    let _transaction = charge_transaction()?;
    let once_active = registry::read_hkcu_flag(H_SUPER_KEY, "Charge.Once").unwrap_or(false);
    let once_pending = registry::read_hkcu_flag(H_SUPER_KEY, ONCE_PENDING_KEY).unwrap_or(false);
    let saw_charger =
        registry::read_hkcu_flag(H_SUPER_KEY, "Charge.OnceSawCharger").unwrap_or(false);
    match decide_charge_once_recovery(once_active, once_pending, saw_charger, plugged_in) {
        ChargeOnceRecoveryAction::MarkSawCharger => {
            registry::write_hkcu_flag(H_SUPER_KEY, "Charge.OnceSawCharger", Some(true))?;
            Ok(false)
        }
        ChargeOnceRecoveryAction::RollbackInterruptedEnable
        | ChargeOnceRecoveryAction::RestoreAfterOfflineUnplug => {
            if !crate::native::win32::is_elevated() {
                return Err("需要管理员权限恢复原充电保护方案".into());
            }
            restore_previous_preset(false)?;
            Ok(true)
        }
        ChargeOnceRecoveryAction::None => Ok(false),
    }
}

fn restore_previous_preset(allow_uac: bool) -> Result<(), String> {
    let prev_chosen = registry::read_hkcu_string(H_SUPER_KEY, ONCE_PREV_CHOSEN_KEY)
        .or_else(|| registry::read_hkcu_string(H_SUPER_KEY, "Charge.Chosen"))
        .unwrap_or_else(|| "Home".into());
    let prev_id = registry::read_hkcu_string(H_SUPER_KEY, ONCE_PREV_ID_KEY)
        .or_else(selected_profile_id)
        .unwrap_or_else(|| prev_chosen.clone());
    privileged::run_action("charge-limit", &prev_chosen, allow_uac)?;
    save_selected_preset(&prev_id, &prev_chosen)
}

pub(crate) fn toggle_charge_once() -> Result<(), String> {
    let _transaction = charge_transaction()?;
    let active = registry::read_hkcu_flag(H_SUPER_KEY, "Charge.Once").unwrap_or(false);
    let pending = registry::read_hkcu_flag(H_SUPER_KEY, ONCE_PENDING_KEY).unwrap_or(false);
    set_charge_once(!active && !pending, crate::native::win32::get_power_state().plugged_in)
}

pub fn set_charge_once(on: bool, plugged_in: bool) -> Result<(), String> {
    let _transaction = charge_transaction()?;
    if !on {
        return restore_previous_preset(true);
    }
    if registry::read_hkcu_flag(H_SUPER_KEY, "Charge.Once").unwrap_or(false) {
        return Ok(());
    }
    if registry::read_hkcu_flag(H_SUPER_KEY, ONCE_PENDING_KEY).unwrap_or(false) {
        return Err("上次单次满充结果未确认，请先选择充电保护方案".into());
    }
    let prev_chosen = registry::read_hkcu_string(H_SUPER_KEY, "Charge.Chosen")
        .unwrap_or_else(|| "Home".into());
    let prev_id = selected_profile_id().unwrap_or_else(|| prev_chosen.clone());
    registry::write_hkcu_string(H_SUPER_KEY, ONCE_PREV_ID_KEY, Some(&prev_id))?;
    registry::write_hkcu_string(H_SUPER_KEY, ONCE_PREV_CHOSEN_KEY, Some(&prev_chosen))?;
    enable_charge_once(
        plugged_in,
        |key, value| registry::write_hkcu_flag(H_SUPER_KEY, key, value),
        || privileged::run_action_detailed("charge-limit", "Off", true),
    )
}

fn enable_charge_once(
    plugged_in: bool,
    mut write: impl FnMut(&str, Option<bool>) -> Result<(), String>,
    apply_off: impl FnOnce() -> Result<PrivilegedOutcome, String>,
) -> Result<(), String> {
    write("Charge.OnceSawCharger", Some(plugged_in))?;
    write(ONCE_PENDING_KEY, Some(true))?;
    match apply_off() {
        Ok(outcome) => outcome.confirmed()?,
        Err(err) if crate::native::wmi::is_result_unknown(&err) => return Err(err),
        Err(err) => {
            // Only a definite failure before the first EC write can cancel intent.
            write(ONCE_PENDING_KEY, None)?;
            return Err(err);
        }
    }
    write("Charge.Once", Some(true))?;
    write(ONCE_PENDING_KEY, None)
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

    #[test]
    fn validates_profile_names_and_rejects_builtin_collisions() {
        assert_eq!(validate_profile_name("  工位常插电 ").unwrap(), "工位常插电");
        assert!(validate_profile_name("").is_err());
        assert!(validate_profile_name("   ").is_err());
        for reserved in ["家用", "办公", "差旅", "不限制", "Home", "office", "OFF", "单次满充"] {
            assert!(validate_profile_name(reserved).is_err(), "should reject {reserved}");
        }
    }

    #[test]
    fn migrates_legacy_custom_profile_without_fabricating_defaults() {
        let (none, bak, was_custom) = migrate_legacy_custom_profile(Some("Home"), None, None);
        assert!(none.is_none());
        assert!(bak.is_none());
        assert!(!was_custom);

        let (p, bak, was_custom) =
            migrate_legacy_custom_profile(Some("Custom:50-80"), Some(45), Some(75));
        let p = p.expect("valid legacy custom");
        assert_eq!((p.name.as_str(), p.start, p.end), ("我的方案", 50, 80));
        assert!(bak.is_some());
        assert!(was_custom);

        let (p2, bak2, was_custom2) =
            migrate_legacy_custom_profile(Some("Home"), Some(55), Some(85));
        let p2 = p2.expect("valid stored custom");
        assert_eq!((p2.start, p2.end), (55, 85));
        assert!(bak2.is_none());
        assert!(!was_custom2);

        // Even when range equals Office (70-90), stable selected_id keeps the custom profile selected.
        assert_eq!(
            resolve_selected_id(Some("custom_1"), Some("Custom:70-90"), Some("Office"), Some("custom_1")),
            Some("custom_1".into())
        );
    }

    #[test]
    fn manages_multiple_custom_profiles_with_duplicate_and_limit_checks() {
        let mut list = Vec::new();
        let p1 = apply_upsert_profile(&mut list, None, "工位常插电", 50, 80).unwrap();
        assert_eq!(p1.id, "custom_1");
        let p2 = apply_upsert_profile(&mut list, None, "夜间养护", 40, 75).unwrap();
        assert_eq!(p2.id, "custom_2");
        assert!(apply_upsert_profile(&mut list, None, "工位常插电", 45, 85).is_err());
        // Updating an existing profile in-place keeps its ID and allows reusing its name.
        let p1_upd = apply_upsert_profile(&mut list, Some(&p1.id), "工位常插电", 55, 85).unwrap();
        assert_eq!((p1_upd.id.as_str(), p1_upd.start, p1_upd.end), ("custom_1", 55, 85));
        assert_eq!(
            resolve_selected_id_in(Some("custom_2"), None, None, &list),
            Some("custom_2".into())
        );
        assert_eq!(
            expected_range_for_selection_in(Some("custom_2"), &list),
            Some((40, 75))
        );
    }

    #[test]
    fn charge_once_commit_failure_keeps_pending() {
        use std::cell::Cell;

        let pending = Cell::new(false);
        let applied = Cell::new(false);
        let result = enable_charge_once(
            true,
            |key, value| {
                match key {
                    "Charge.OnceSawCharger" => assert_eq!(value, Some(true)),
                    ONCE_PENDING_KEY => pending.set(value == Some(true)),
                    "Charge.Once" => {
                        assert!(applied.get() && pending.get());
                        assert_eq!(value, Some(true));
                        return Err("commit failed".into());
                    }
                    _ => panic!("unexpected key {key}"),
                }
                Ok(())
            },
            || {
                assert!(pending.get());
                applied.set(true);
                Ok(PrivilegedOutcome::Applied)
            },
        );
        assert_eq!(result.unwrap_err(), "commit failed");
        assert!(applied.get() && pending.get());
        assert_eq!(
            decide_charge_once_recovery(false, pending.get(), true, false),
            ChargeOnceRecoveryAction::RollbackInterruptedEnable
        );
    }

    #[test]
    fn charge_once_distinguishes_refused_unknown_and_committed_writes() {
        for (outcome, keep_pending, active) in [
            (Err("UAC cancelled".to_string()), false, false),
            (Err(crate::native::wmi::result_unknown("timeout")), true, false),
            (Ok(PrivilegedOutcome::Unconfirmed), true, false),
            (Ok(PrivilegedOutcome::Applied), false, true),
        ] {
            let mut pending = false;
            let mut committed = false;
            let result = enable_charge_once(
                false,
                |key, value| {
                    match key {
                        ONCE_PENDING_KEY => pending = value == Some(true),
                        "Charge.Once" => {
                            assert!(pending);
                            committed = value == Some(true);
                        }
                        _ => {}
                    }
                    Ok(())
                },
                || outcome,
            );
            assert_eq!((result.is_ok(), pending, committed), (active, keep_pending, active));
        }
    }

    #[test]
    fn charge_once_checks_both_pending_writes() {
        for fail_at in [Some(true), None] {
            let mut committed = false;
            let result = enable_charge_once(
                true,
                |key, value| {
                    if key == ONCE_PENDING_KEY && value == fail_at {
                        return Err("pending write failed".into());
                    }
                    if key == "Charge.Once" {
                        committed = true;
                    }
                    Ok(())
                },
                || {
                    assert!(fail_at.is_none(), "EC write before recording recovery intent");
                    Ok(PrivilegedOutcome::Applied)
                },
            );
            assert_eq!(result.unwrap_err(), "pending write failed");
            assert_eq!(committed, fail_at.is_none());
        }
    }

    #[test]
    fn charge_queue_finishes_off_before_the_next_selection() {
        use std::sync::mpsc::channel;
        use std::time::Duration;

        let (sent, received) = channel();
        let (release, wait) = channel();
        let off = sent.clone();
        let timeout = Duration::from_secs(5);
        assert!(enqueue_charge(move || {
            let result = write_charge_window(
                0,
                100,
                |s, e| {
                    off.send((s, e)).unwrap();
                    Ok(())
                },
                |duration| {
                    assert_eq!(duration, Duration::from_secs(1));
                    wait.recv_timeout(timeout).unwrap();
                },
            );
            assert_eq!(result.unwrap(), PrivilegedOutcome::Applied);
        }));
        assert_eq!(received.recv_timeout(timeout).unwrap(), (0, 0));
        assert!(enqueue_charge(move || sent.send((40, 70)).unwrap()));
        release.send(()).unwrap();
        assert_eq!(received.recv_timeout(timeout).unwrap(), (0, 100));
        assert_eq!(received.recv_timeout(timeout).unwrap(), (40, 70));
    }

    #[test]
    fn decides_charge_once_startup_recovery_actions() {
        assert_eq!(
            decide_charge_once_recovery(false, true, false, false),
            ChargeOnceRecoveryAction::RollbackInterruptedEnable
        );
        assert_eq!(
            decide_charge_once_recovery(false, true, true, true),
            ChargeOnceRecoveryAction::RollbackInterruptedEnable
        );
        assert_eq!(
            decide_charge_once_recovery(true, false, false, true),
            ChargeOnceRecoveryAction::MarkSawCharger
        );
        assert_eq!(
            decide_charge_once_recovery(true, false, true, false),
            ChargeOnceRecoveryAction::RestoreAfterOfflineUnplug
        );
        assert_eq!(
            decide_charge_once_recovery(false, false, false, true),
            ChargeOnceRecoveryAction::None
        );
        assert_eq!(
            decide_charge_once_recovery(true, false, true, true),
            ChargeOnceRecoveryAction::None
        );
        assert_eq!(
            decide_charge_once_recovery(true, false, false, false),
            ChargeOnceRecoveryAction::None
        );
        // Active flag wins over a stale pending marker
        assert_eq!(
            decide_charge_once_recovery(true, true, true, false),
            ChargeOnceRecoveryAction::RestoreAfterOfflineUnplug
        );
    }
}
