use crate::maintenance::logger;
use crate::native::registry::{self, H_SUPER_KEY};
use crate::native::win32;
use serde::Serialize;
use std::ptr::null_mut;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows::core::GUID;
use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::System::Power::{
    PowerGetActiveScheme, PowerReadACValueIndex, PowerReadDCValueIndex, PowerSetActiveScheme,
    PowerWriteACValueIndex, PowerWriteDCValueIndex,
};

// Standard Windows PowerCFG subgroup & setting GUIDs
const SUB_PROCESSOR: GUID = GUID::from_u128(0x54533251_82be_4824_96c1_47b60b740d00);
const PERFBOOSTMODE: GUID = GUID::from_u128(0xbe337238_0d82_4146_a960_4f3749d470c7);
const PROCFREQMAX: GUID = GUID::from_u128(0x75b0ae3f_bce0_45a7_8c89_c9611c25e100);
const PROCFREQMAX1: GUID = GUID::from_u128(0x75b0ae3f_bce0_45a7_8c89_c9611c25e101);

const SUB_SLEEP: GUID = GUID::from_u128(0x238c9fa8_0aad_41ed_83f4_97be242c8f20);
const HIBERNATEIDLE: GUID = GUID::from_u128(0x9d7815a6_7ee4_497e_8888_515a05f02364);

const SUB_ENERGYSAVER: GUID = GUID::from_u128(0xde830923_a562_41af_a086_e3a2c6bad2da);
const ESBATTTHRESHOLD: GUID = GUID::from_u128(0xe69653ca_cf7f_4f05_aa73_cb833fa90ad4);

// Intel Graphics Power Plan (0=Max Battery, 1=Balanced, 2=Max Performance)
const SUB_INTEL_GRAPHICS: GUID = GUID::from_u128(0x44f3beca_a7c0_460e_9df2_bb8b99e0cba6);
const INTEL_GRAPHICS_PLAN: GUID = GUID::from_u128(0x3619c3f2_afb2_4afc_b0e9_e7fef372de36);

// Switchable Dynamic Graphics / AMD iGPU (0=Force Power-Saving, 1=Optimize Power Savings, 2=Optimize Perf, 3=Maximize Perf)
const SUB_SWITCHABLE_GRAPHICS: GUID = GUID::from_u128(0xe276e160_7cb0_43c6_b20b_73f5dce39954);
const SWITCHABLE_GRAPHICS_SETTING: GUID = GUID::from_u128(0xa1662ab2_9d34_4e53_ba8b_2639b9e20857);

// Windows Adaptive Brightness (Ambient Light Sensor)
const SUB_VIDEO: GUID = GUID::from_u128(0x7516b95f_f776_4464_8c53_06167f40cc99);
const ADAPTBRIGHT: GUID = GUID::from_u128(0xfbd9aa66_9553_4097_ba44_ed6e9d65eab8);

pub const GAMING_FREQ_CAP_MHZ: u32 = 3600;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PowerTuningState {
    /// "full" | "gaming" | "efficient" | "off"
    pub turbo_mode: String,
    /// "battery" | "balanced" | "performance"
    pub igpu_mode: String,
    /// Windows Adaptive Brightness (ALS)
    pub adaptive_brightness: bool,
    /// Battery hibernate-after-sleep timeout in seconds: 0 (Off), 1800 (30m), 3600 (1h), 7200 (2h)
    pub sleep_hibernate_dc_secs: u32,
    /// Windows Battery Saver threshold percent: 0 (Off), 20, 30, 100 (Always)
    pub battery_saver_threshold: u32,
    /// Extended Battery Auto-Saver settings
    pub auto_saver_enabled: bool,
    pub auto_saver_disable_turbo: bool,
    pub auto_saver_dim_delta: u32,
}

pub fn decode_turbo_mode(boost_mode: u32, max_freq_mhz: u32) -> &'static str {
    if boost_mode == 0 {
        "off"
    } else if max_freq_mhz > 0 && max_freq_mhz <= GAMING_FREQ_CAP_MHZ {
        "gaming"
    } else if boost_mode == 3 || boost_mode == 4 {
        "efficient"
    } else {
        "full"
    }
}

pub fn encode_turbo_mode(mode: &str) -> Result<(u32, u32), String> {
    match mode.trim().to_ascii_lowercase().as_str() {
        "full" => Ok((2, 0)),
        "gaming" => Ok((2, GAMING_FREQ_CAP_MHZ)),
        "efficient" => Ok((4, 0)),
        "off" => Ok((0, 0)),
        _ => Err(format!("Unknown CPU Turbo Boost mode: {mode}")),
    }
}

fn read_power_value_for(
    scheme: Option<&GUID>,
    subgroup: &GUID,
    setting: &GUID,
    dc: bool,
) -> Option<u32> {
    unsafe {
        let mut active_ptr: *mut GUID = null_mut();
        let target_ptr: *const GUID = match scheme {
            Some(g) => g as *const GUID,
            None => {
                if PowerGetActiveScheme(None, &mut active_ptr).is_err() || active_ptr.is_null() {
                    return None;
                }
                active_ptr as *const GUID
            }
        };
        let mut val = 0u32;
        let ok = if dc {
            PowerReadDCValueIndex(
                None,
                Some(target_ptr),
                Some(subgroup),
                Some(setting),
                &mut val,
            ) == 0
        } else {
            PowerReadACValueIndex(
                None,
                Some(target_ptr),
                Some(subgroup),
                Some(setting),
                &mut val,
            )
            .0 == 0
        };
        if !active_ptr.is_null() {
            let _ = LocalFree(HLOCAL(active_ptr as *mut _));
        }
        if ok {
            Some(val)
        } else {
            None
        }
    }
}

fn read_power_value(subgroup: &GUID, setting: &GUID, dc: bool) -> Option<u32> {
    read_power_value_for(None, subgroup, setting, dc)
}

fn parse_optional_scheme_guid(scheme_guid: Option<&str>) -> Result<Option<GUID>, String> {
    match scheme_guid.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(raw) => win32::parse_guid(raw)
            .map(Some)
            .ok_or_else(|| format!("Invalid power scheme GUID: {raw}")),
    }
}

static OWN_POWER_WRITE_UNTIL_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static ACTIVE_OWN_POWER_WRITES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

const POWER_TRANSITION_MUTEX: &str = r"Local\MagicDeckPowerTransition";

/// Serializes hardware changes that can alter the display topology or the active
/// AC/DC power state across tray, startup, window-only, and watcher processes.
pub(crate) fn acquire_power_transition_lock(
) -> Result<crate::native::named_mutex::Guard, String> {
    crate::native::named_mutex::Guard::acquire(POWER_TRANSITION_MUTEX, 30_000)
}

pub(crate) struct OwnPowerWriteGuard;

impl OwnPowerWriteGuard {
    pub(crate) fn enter() -> Self {
        ACTIVE_OWN_POWER_WRITES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        note_own_power_write(250);
        Self
    }
}

impl Drop for OwnPowerWriteGuard {
    fn drop(&mut self) {
        note_own_power_write(200);
        ACTIVE_OWN_POWER_WRITES.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

fn monotonic_ms() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as u64
        + 1
}

pub(crate) fn note_own_power_write(window_ms: u64) {
    let deadline = monotonic_ms().saturating_add(window_ms);
    let _ = OWN_POWER_WRITE_UNTIL_MS.fetch_max(deadline, std::sync::atomic::Ordering::SeqCst);
}

pub(crate) fn is_recent_own_power_write() -> bool {
    ACTIVE_OWN_POWER_WRITES.load(std::sync::atomic::Ordering::SeqCst) > 0
        || monotonic_ms() <= OWN_POWER_WRITE_UNTIL_MS.load(std::sync::atomic::Ordering::SeqCst)
}

pub(crate) fn set_power_overlay_mode_guarded(mode: &str) -> Result<(), String> {
    let _transition = acquire_power_transition_lock()?;
    let _own = OwnPowerWriteGuard::enter();
    note_own_power_write(600);
    let res = win32::set_power_overlay_mode(mode);
    note_own_power_write(600);
    res
}

fn flush_active_scheme_if_current(scheme: Option<&GUID>) {
    unsafe {
        let mut active_ptr: *mut GUID = null_mut();
        if PowerGetActiveScheme(None, &mut active_ptr).is_err() || active_ptr.is_null() {
            return;
        }
        let target_guid = match scheme {
            Some(g) => *g,
            None => *active_ptr,
        };
        let is_active = target_guid == *active_ptr;
        let _ = LocalFree(HLOCAL(active_ptr as *mut _));
        if is_active {
            let _ = PowerSetActiveScheme(None, Some(&target_guid));
        }
    }
}

fn write_power_value_raw(
    scheme: Option<&GUID>,
    subgroup: &GUID,
    setting: &GUID,
    ac: bool,
    dc: bool,
    value: u32,
) -> Result<(), String> {
    note_own_power_write(200);
    unsafe {
        let mut active_ptr: *mut GUID = null_mut();
        if PowerGetActiveScheme(None, &mut active_ptr).is_err() || active_ptr.is_null() {
            return Err("Could not read active power scheme".into());
        }
        let target_guid: GUID = match scheme {
            Some(g) => *g,
            None => *active_ptr,
        };
        let _ = LocalFree(HLOCAL(active_ptr as *mut _));

        let mut err = 0u32;
        if ac {
            let e =
                PowerWriteACValueIndex(None, &target_guid, Some(subgroup), Some(setting), value).0;
            if e != 0 {
                err = e;
            }
        }
        if dc {
            let e =
                PowerWriteDCValueIndex(None, &target_guid, Some(subgroup), Some(setting), value);
            if e != 0 {
                err = e;
            }
        }
        if err != 0 {
            return Err(format!("PowerWriteValueIndex failed: {err}"));
        }
        Ok(())
    }
}

fn write_power_value_for(
    scheme: Option<&GUID>,
    subgroup: &GUID,
    setting: &GUID,
    ac: bool,
    dc: bool,
    value: u32,
) -> Result<(), String> {
    write_power_value_raw(scheme, subgroup, setting, ac, dc, value)?;
    flush_active_scheme_if_current(scheme);
    Ok(())
}

fn write_power_value(
    subgroup: &GUID,
    setting: &GUID,
    ac: bool,
    dc: bool,
    value: u32,
) -> Result<(), String> {
    let _transition = acquire_power_transition_lock()?;
    write_power_value_for(None, subgroup, setting, ac, dc, value)
}

pub fn read_turbo_mode() -> String {
    let dc = !win32::get_power_state().plugged_in;
    let boost = read_power_value(&SUB_PROCESSOR, &PERFBOOSTMODE, dc).unwrap_or(2);
    let freq = read_power_value(&SUB_PROCESSOR, &PROCFREQMAX, dc).unwrap_or(0);
    decode_turbo_mode(boost, freq).to_string()
}

/// An AC and a DC index in the same scheme are two different settings.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TurboTarget {
    pub scheme_guid: String,
    pub plugged_in: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TurboValues {
    pub boost: u32,
    pub freq: u32,
    pub freq1: Option<u32>,
}

impl serde::Serialize for TurboValues {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        (self.boost, self.freq, self.freq1).serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for TurboValues {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TurboValuesVisitor;

        impl<'de> serde::de::Visitor<'de> for TurboValuesVisitor {
            type Value = TurboValues;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a 2- or 3-element turbo values array")
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let boost = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(0, &self))?;
                let freq = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(1, &self))?;
                let freq1 = seq.next_element::<Option<u32>>()?.flatten();
                if seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                    return Err(serde::de::Error::invalid_length(4, &self));
                }
                Ok(TurboValues { boost, freq, freq1 })
            }
        }

        deserializer.deserialize_seq(TurboValuesVisitor)
    }
}

impl TurboValues {
    pub(crate) const fn new(boost: u32, freq: u32, freq1: Option<u32>) -> Self {
        Self { boost, freq, freq1 }
    }

    pub(crate) fn from_mode(mode: &str, has_freq1: bool) -> Result<Self, String> {
        let (boost, freq) = encode_turbo_mode(mode)?;
        Ok(Self {
            boost,
            freq,
            freq1: has_freq1.then_some(freq),
        })
    }

    pub(crate) const fn partial_after_boost(before: Self, target: Self) -> Self {
        Self {
            boost: target.boost,
            freq: before.freq,
            freq1: before.freq1,
        }
    }

    pub(crate) const fn partial_after_freq0(before: Self, target: Self) -> Self {
        Self {
            boost: target.boost,
            freq: target.freq,
            freq1: before.freq1,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TurboField {
    Boost,
    Freq0,
    Freq1,
}

pub(crate) fn confirmed_power_source() -> Option<bool> {
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    let mut status = SYSTEM_POWER_STATUS::default();
    unsafe { GetSystemPowerStatus(&mut status) }.ok()?;
    match status.ACLineStatus {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

impl TurboTarget {
    pub(crate) fn current() -> Option<Self> {
        Some(Self {
            scheme_guid: win32::get_active_power_scheme_guid()?.to_ascii_lowercase(),
            plugged_in: confirmed_power_source()?,
        })
    }

    pub(crate) fn read(&self) -> Option<TurboValues> {
        // Never substitute the active scheme or UI defaults for an unavailable key.
        let scheme = parse_optional_scheme_guid(Some(&self.scheme_guid)).ok()??;
        let get = |setting| {
            read_power_value_for(Some(&scheme), &SUB_PROCESSOR, setting, !self.plugged_in)
        };
        Some(TurboValues::new(
            get(&PERFBOOSTMODE)?,
            get(&PROCFREQMAX)?,
            get(&PROCFREQMAX1),
        ))
    }

    pub(crate) fn write(&self, expected: TurboValues, values: TurboValues) -> Result<(), String> {
        let scheme = win32::parse_guid(&self.scheme_guid).ok_or("Invalid turbo target")?;
        let _transition = acquire_power_transition_lock()?;
        let _lock = crate::native::named_mutex::Guard::acquire(r"Local\MagicDeckTurbo", 3000)?;
        let source_matches = || confirmed_power_source() == Some(self.plugged_in);
        if !source_matches() {
            return Err("Power source changed before turbo write".into());
        }
        let _own = OwnPowerWriteGuard::enter();
        note_own_power_write(600);
        let result = write_turbo_values(
            expected,
            values,
            || source_matches().then(|| self.read()).flatten(),
            |field, value| {
                if !source_matches() {
                    return Err("Power source changed during turbo write".into());
                }
                let setting = match field {
                    TurboField::Boost => &PERFBOOSTMODE,
                    TurboField::Freq0 => &PROCFREQMAX,
                    TurboField::Freq1 => &PROCFREQMAX1,
                };
                write_power_value_raw(
                    Some(&scheme),
                    &SUB_PROCESSOR,
                    setting,
                    self.plugged_in,
                    !self.plugged_in,
                    value,
                )
            },
        );
        // A rollback can address a now-inactive scheme. Never reactivate it.
        flush_active_scheme_if_current(Some(&scheme));
        invalidate_state_cache();
        note_own_power_write(600);
        if !source_matches() {
            Err("Power source changed after turbo write".into())
        } else {
            result
        }
    }
}

fn write_turbo_values(
    before: TurboValues,
    after: TurboValues,
    read: impl Fn() -> Option<TurboValues>,
    mut write: impl FnMut(TurboField, u32) -> Result<(), String>,
) -> Result<(), String> {
    if before.freq1.is_some() && after.freq1.is_none() {
        return Err("Cannot unset hybrid PROCFREQMAX1 index".into());
    }
    if read() != Some(before) {
        return Err("Turbo indices unavailable or changed before write".into());
    }
    if before.boost != after.boost {
        write(TurboField::Boost, after.boost)?;
    }
    let after_boost = TurboValues::partial_after_boost(before, after);
    if before.freq != after.freq {
        if read() != Some(after_boost) {
            return Err("Turbo indices unavailable or changed between writes".into());
        }
        if let Err(e) = write(TurboField::Freq0, after.freq) {
            if before.boost != after.boost && read() == Some(after_boost) {
                write(TurboField::Boost, before.boost)
                    .map_err(|undo| format!("{e}; boost rollback failed: {undo}"))?;
            }
            return Err(e);
        }
    }
    let after_freq0 = TurboValues::partial_after_freq0(before, after);
    if before.freq1 != after.freq1 {
        let Some(target_freq1) = after.freq1 else {
            return Err("Cannot unset hybrid PROCFREQMAX1 index".into());
        };
        if read() != Some(after_freq0) {
            return Err("Turbo indices unavailable or changed between writes".into());
        }
        if let Err(e) = write(TurboField::Freq1, target_freq1) {
            if read() == Some(after_freq0) {
                let mut undo_errs = Vec::new();
                if before.freq != after.freq {
                    if let Err(undo) = write(TurboField::Freq0, before.freq) {
                        undo_errs.push(format!("freq0 rollback failed: {undo}"));
                    }
                }
                if before.boost != after.boost && read() == Some(after_boost) {
                    if let Err(undo) = write(TurboField::Boost, before.boost) {
                        undo_errs.push(format!("boost rollback failed: {undo}"));
                    }
                }
                if !undo_errs.is_empty() {
                    return Err(format!("{e}; {}", undo_errs.join("; ")));
                }
            }
            return Err(e);
        }
    }
    if read() != Some(after) {
        return Err("Unable to verify turbo indices".into());
    }
    Ok(())
}

pub fn set_turbo_mode(mode: &str) -> Result<(), String> {
    let _ = encode_turbo_mode(mode)?;
    let target = TurboTarget::current().ok_or("Cannot determine the active turbo target")?;
    let before = target.read().ok_or("Cannot read original turbo indices")?;
    let values = TurboValues::from_mode(mode, before.freq1.is_some())?;
    target.write(before, values)?;
    let canonical = decode_turbo_mode(values.boost, values.freq);
    registry::write_hkcu_string(H_SUPER_KEY, "Power.TurboMode", Some(canonical))
}

pub fn read_sleep_hibernate_dc_secs() -> u32 {
    read_power_value(&SUB_SLEEP, &HIBERNATEIDLE, true).unwrap_or(0)
}

pub fn set_sleep_hibernate_dc_secs(secs: u32) -> Result<(), String> {
    let clamped = match secs {
        0 => 0,
        1..=1800 => 1800,
        1801..=3600 => 3600,
        _ => 7200,
    };
    write_power_value(&SUB_SLEEP, &HIBERNATEIDLE, false, true, clamped)?;
    let _ = registry::write_hkcu_dword(H_SUPER_KEY, "Power.SleepHibernateDcSecs", Some(clamped));
    invalidate_state_cache();
    Ok(())
}

pub fn read_battery_saver_threshold() -> u32 {
    read_power_value(&SUB_ENERGYSAVER, &ESBATTTHRESHOLD, true).unwrap_or(20)
}

pub fn set_battery_saver_threshold(percent: u32) -> Result<(), String> {
    let clamped = percent.min(100);
    write_power_value(&SUB_ENERGYSAVER, &ESBATTTHRESHOLD, false, true, clamped)?;
    let _ = registry::write_hkcu_dword(H_SUPER_KEY, "Power.BatterySaverThreshold", Some(clamped));
    invalidate_state_cache();
    Ok(())
}

pub fn decode_igpu_mode(intel_val: Option<u32>, amd_val: Option<u32>) -> &'static str {
    if let Some(v) = intel_val {
        match v {
            0 => "battery",
            2 => "performance",
            _ => "balanced",
        }
    } else if let Some(v) = amd_val {
        match v {
            0 | 1 => "battery",
            3 => "performance",
            _ => "balanced",
        }
    } else {
        "balanced"
    }
}

pub fn encode_igpu_mode(mode: &str) -> Result<(u32, u32), String> {
    match mode.trim().to_ascii_lowercase().as_str() {
        "battery" => Ok((0, 0)),
        "balanced" => Ok((1, 2)),
        "performance" => Ok((2, 3)),
        _ => Err(format!("Unknown iGPU power mode: {mode}")),
    }
}

pub fn read_igpu_mode() -> String {
    let dc = !win32::get_power_state().plugged_in;
    let intel = read_power_value(&SUB_INTEL_GRAPHICS, &INTEL_GRAPHICS_PLAN, dc);
    let amd = read_power_value(&SUB_SWITCHABLE_GRAPHICS, &SWITCHABLE_GRAPHICS_SETTING, dc);
    decode_igpu_mode(intel, amd).to_string()
}

pub fn set_igpu_mode(mode: &str) -> Result<(), String> {
    let (intel_v, amd_v) = encode_igpu_mode(mode)?;
    let _transition = acquire_power_transition_lock()?;
    let plugged = confirmed_power_source().ok_or("Cannot determine the current power source")?;
    let r_intel = write_power_value(
        &SUB_INTEL_GRAPHICS,
        &INTEL_GRAPHICS_PLAN,
        plugged,
        !plugged,
        intel_v,
    );
    if confirmed_power_source() != Some(plugged) {
        return Err("Power source changed while applying iGPU mode".into());
    }
    let r_amd = write_power_value(
        &SUB_SWITCHABLE_GRAPHICS,
        &SWITCHABLE_GRAPHICS_SETTING,
        plugged,
        !plugged,
        amd_v,
    );
    if r_intel.is_err() && r_amd.is_err() {
        return r_intel;
    }
    if confirmed_power_source() != Some(plugged) {
        return Err("Power source changed while applying iGPU mode".into());
    }
    let canonical = decode_igpu_mode(Some(intel_v), Some(amd_v));
    let _ = registry::write_hkcu_string(H_SUPER_KEY, "Power.IgpuMode", Some(canonical));
    invalidate_state_cache();
    Ok(())
}

pub fn read_adaptive_brightness() -> bool {
    let dc = !win32::get_power_state().plugged_in;
    read_power_value(&SUB_VIDEO, &ADAPTBRIGHT, dc).unwrap_or(0) != 0
}

pub fn set_adaptive_brightness(enabled: bool) -> Result<(), String> {
    let val = if enabled { 1u32 } else { 0u32 };
    let _transition = acquire_power_transition_lock()?;
    let plugged = confirmed_power_source().ok_or("Cannot determine the current power source")?;
    write_power_value(&SUB_VIDEO, &ADAPTBRIGHT, plugged, !plugged, val)?;
    let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Display.AdaptiveBrightness", Some(enabled));
    invalidate_state_cache();
    Ok(())
}

pub fn set_auto_saver(enabled: bool, disable_turbo: bool, dim_delta: u32) -> Result<(), String> {
    let dim = match dim_delta {
        0 => 0,
        1..=15 => 15,
        16..=25 => 20,
        _ => 30,
    };
    registry::write_hkcu_flag(H_SUPER_KEY, "Power.AutoSaverEnabled", Some(enabled))?;
    registry::write_hkcu_flag(
        H_SUPER_KEY,
        "Power.AutoSaverDisableTurbo",
        Some(disable_turbo),
    )?;
    registry::write_hkcu_dword(H_SUPER_KEY, "Power.AutoSaverDimDelta", Some(dim))?;
    invalidate_state_cache();
    Ok(())
}

/// Applies or reverts Extended Battery Auto-Saver on AC/DC transitions (DC index only).
pub fn handle_power_source_change(plugged_in: bool) {
    let Ok(_transition) = acquire_power_transition_lock() else {
        logger::warn("Could not acquire power transition lock for auto-saver");
        return;
    };
    if win32::get_power_state().plugged_in != plugged_in {
        logger::info(&format!(
            "Ignoring stale auto-saver power source hint (hint={plugged_in})"
        ));
        return;
    }
    let enabled = registry::read_hkcu_flag(H_SUPER_KEY, "Power.AutoSaverEnabled").unwrap_or(false);
    if !enabled {
        return;
    }
    let disable_turbo =
        registry::read_hkcu_flag(H_SUPER_KEY, "Power.AutoSaverDisableTurbo").unwrap_or(true);
    let dim_delta = registry::read_hkcu_dword(H_SUPER_KEY, "Power.AutoSaverDimDelta").unwrap_or(20);
    let was_active =
        registry::read_hkcu_flag(H_SUPER_KEY, "Power.AutoSaverActive").unwrap_or(false);

    if !plugged_in && !was_active {
        // Switching to battery: save current DC state and apply DC power-saving overrides only
        if disable_turbo {
            if let Some(key) = TurboTarget::current().filter(|k| !k.plugged_in) {
                if let Some(before) = key.read().filter(|v| v.boost != 0) {
                    let name = "Power.AutoSaverPrevTurbo";
                    if registry::read_hkcu_string(H_SUPER_KEY, name).is_none() {
                        if let Ok(raw) = serde_json::to_string(&(&key, before)) {
                            if registry::write_hkcu_string(H_SUPER_KEY, name, Some(&raw)).is_ok() {
                                let off = TurboValues::new(0, 0, before.freq1.map(|_| 0));
                                if let Err(e) = key.write(before, off) {
                                    logger::warn(&format!("Auto-saver turbo: {e}"));
                                }
                            }
                        }
                    }
                }
            }
        }
        if dim_delta > 0 {
            if let Some(cur_b) = crate::native::wmi::read_display_brightness() {
                let _ = registry::write_hkcu_dword(
                    H_SUPER_KEY,
                    "Power.AutoSaverPrevBrightness",
                    Some(cur_b as u32),
                );
                let target = cur_b.saturating_sub(dim_delta as u8).max(10);
                let _ = crate::native::wmi::set_display_brightness(target);
            }
        }
        let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Power.AutoSaverActive", Some(true));
    } else if plugged_in
        && (was_active
            || registry::read_hkcu_string(H_SUPER_KEY, "Power.AutoSaverPrevTurbo").is_some())
    {
        // Legacy labels lack both a scheme and exact values. Do not guess a target.
        let name = "Power.AutoSaverPrevTurbo";
        let mut turbo_done = true;
        if let Some(raw) = registry::read_hkcu_string(H_SUPER_KEY, name) {
            if let Ok((key, before)) = serde_json::from_str::<(TurboTarget, TurboValues)>(&raw) {
                if !key.plugged_in {
                    turbo_done = false;
                    if let Some(current) = key.read() {
                        let restore_target = resolve_autosaver_restore(current, before);
                        let done = match restore_target {
                            None => true,
                            Some(target) => key.write(current, target).is_ok(),
                        };
                        if done {
                            let _ = registry::write_hkcu_string(H_SUPER_KEY, name, None);
                            turbo_done = true;
                        }
                    }
                }
            } else {
                logger::warn("Ignoring legacy auto-saver turbo label without a scheme");
                let _ = registry::write_hkcu_string(H_SUPER_KEY, name, None);
            }
        }
        let mut brightness_done = true;
        if let Some(prev_b) =
            registry::read_hkcu_dword(H_SUPER_KEY, "Power.AutoSaverPrevBrightness")
        {
            match crate::native::wmi::set_display_brightness((prev_b as u8).min(100)) {
                Ok(()) => {
                    let _ = registry::write_hkcu_dword(
                        H_SUPER_KEY,
                        "Power.AutoSaverPrevBrightness",
                        None,
                    );
                }
                Err(e) => {
                    logger::warn(&format!("Failed to restore auto-saver brightness: {e}"));
                    brightness_done = false;
                }
            }
        }
        if turbo_done && brightness_done {
            let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Power.AutoSaverActive", Some(false));
        }
    }
}

fn resolve_autosaver_restore(current: TurboValues, before: TurboValues) -> Option<TurboValues> {
    let off = TurboValues::new(0, 0, current.freq1.map(|_| 0));
    let partial_freq0 = TurboValues::partial_after_boost(before, off);
    let partial_freq1 = TurboValues::partial_after_freq0(before, off);
    let legacy_match = before.freq1.is_none()
        && current.boost == 0
        && (current.freq == 0 || current.freq == before.freq);
    if !(current == off || current == partial_freq0 || current == partial_freq1 || legacy_match) {
        return None;
    }
    if legacy_match && current.freq1.is_some() {
        Some(TurboValues::new(before.boost, before.freq, current.freq1))
    } else {
        Some(before)
    }
}

fn set_refresh_with_retry(target: u32, expected_plugged: bool) -> bool {
    if win32::get_power_state().plugged_in != expected_plugged
        || crate::features::app_profiles::protect_game_settings()
    {
        return false;
    }
    match win32::set_built_in_refresh_rate(target) {
        Ok(()) => {
            logger::info(&format!(
                "Switched built-in refresh rate to {target} Hz (plugged_in={expected_plugged})"
            ));
            true
        }
        Err(e) => {
            logger::warn(&format!(
                "Refresh rate switch to {target} Hz failed (attempt 1): {e}"
            ));
            std::thread::sleep(Duration::from_millis(500));
            if win32::get_power_state().plugged_in != expected_plugged
                || crate::features::app_profiles::protect_game_settings()
            {
                return false;
            }
            match win32::set_built_in_refresh_rate(target) {
                Ok(()) => {
                    logger::info(&format!(
                        "Switched built-in refresh rate to {target} Hz on retry (plugged_in={expected_plugged})"
                    ));
                    true
                }
                Err(e2) => {
                    logger::warn(&format!(
                        "Refresh rate switch to {target} Hz failed (attempt 2): {e2}"
                    ));
                    false
                }
            }
        }
    }
}

/// Switches built-in panel refresh rate on AC/DC transitions when `Display.AutoRate` is enabled.
pub fn apply_refresh_for_power_source(plugged_in: bool) -> Option<u32> {
    let Ok(_transition) = acquire_power_transition_lock() else {
        logger::warn("Could not acquire power transition lock for refresh reconciliation");
        return None;
    };
    if win32::get_power_state().plugged_in != plugged_in {
        return None;
    }
    if registry::read_hkcu_flag(H_SUPER_KEY, "Display.AutoRate").unwrap_or(false) {
        if let Some(info) = win32::get_built_in_display_info() {
            let wanted = if plugged_in { info.highest_hz } else { 60 };
            if wanted > 0 {
                if info.current_hz != Some(wanted) {
                    let _ = set_refresh_with_retry(wanted, plugged_in);
                }
                return Some(wanted);
            }
        }
    }
    None
}

const POWER_STATE_TTL: Duration = Duration::from_secs(60);
static POWER_STATE_CACHE: Mutex<Option<(PowerTuningState, Instant)>> = Mutex::new(None);

pub fn invalidate_state_cache() {
    if let Ok(mut g) = POWER_STATE_CACHE.lock() {
        *g = None;
    }
}

pub fn read_state() -> PowerTuningState {
    if let Ok(g) = POWER_STATE_CACHE.lock() {
        if let Some((ref st, at)) = *g {
            if at.elapsed() < POWER_STATE_TTL {
                return st.clone();
            }
        }
    }
    let st = PowerTuningState {
        turbo_mode: read_turbo_mode(),
        igpu_mode: read_igpu_mode(),
        adaptive_brightness: read_adaptive_brightness(),
        sleep_hibernate_dc_secs: read_sleep_hibernate_dc_secs(),
        battery_saver_threshold: read_battery_saver_threshold(),
        auto_saver_enabled: registry::read_hkcu_flag(H_SUPER_KEY, "Power.AutoSaverEnabled")
            .unwrap_or(false),
        auto_saver_disable_turbo: registry::read_hkcu_flag(
            H_SUPER_KEY,
            "Power.AutoSaverDisableTurbo",
        )
        .unwrap_or(true),
        auto_saver_dim_delta: registry::read_hkcu_dword(H_SUPER_KEY, "Power.AutoSaverDimDelta")
            .unwrap_or(20),
    };
    if let Ok(mut g) = POWER_STATE_CACHE.lock() {
        *g = Some((st.clone(), Instant::now()));
    }
    st
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_decodes_cpu_turbo_modes() {
        assert_eq!(encode_turbo_mode("full").unwrap(), (2, 0));
        assert_eq!(
            encode_turbo_mode("gaming").unwrap(),
            (2, GAMING_FREQ_CAP_MHZ)
        );
        assert_eq!(encode_turbo_mode("efficient").unwrap(), (4, 0));
        assert_eq!(encode_turbo_mode("off").unwrap(), (0, 0));
        assert!(encode_turbo_mode("invalid").is_err());

        assert_eq!(decode_turbo_mode(2, 0), "full");
        assert_eq!(decode_turbo_mode(2, 3600), "gaming");
        assert_eq!(decode_turbo_mode(2, 3400), "gaming");
        assert_eq!(decode_turbo_mode(4, 0), "efficient");
        assert_eq!(decode_turbo_mode(3, 0), "efficient");
        assert_eq!(decode_turbo_mode(0, 0), "off");
        assert_eq!(decode_turbo_mode(0, 3600), "off");
    }

    #[test]
    fn encodes_and_decodes_igpu_modes() {
        assert_eq!(encode_igpu_mode("battery").unwrap(), (0, 0));
        assert_eq!(encode_igpu_mode("balanced").unwrap(), (1, 2));
        assert_eq!(encode_igpu_mode("performance").unwrap(), (2, 3));
        assert!(encode_igpu_mode("turbo").is_err());

        assert_eq!(decode_igpu_mode(Some(0), None), "battery");
        assert_eq!(decode_igpu_mode(Some(1), None), "balanced");
        assert_eq!(decode_igpu_mode(Some(2), None), "performance");
        assert_eq!(decode_igpu_mode(None, Some(0)), "battery");
        assert_eq!(decode_igpu_mode(None, Some(3)), "performance");
    }

    #[test]
    fn own_power_write_guard_tracks_balance_cleanly() {
        let before = ACTIVE_OWN_POWER_WRITES.load(std::sync::atomic::Ordering::SeqCst);
        {
            let _g1 = OwnPowerWriteGuard::enter();
            assert!(is_recent_own_power_write());
            assert_eq!(
                ACTIVE_OWN_POWER_WRITES.load(std::sync::atomic::Ordering::SeqCst),
                before + 1
            );
            {
                let _g2 = OwnPowerWriteGuard::enter();
                assert_eq!(
                    ACTIVE_OWN_POWER_WRITES.load(std::sync::atomic::Ordering::SeqCst),
                    before + 2
                );
            }
            assert_eq!(
                ACTIVE_OWN_POWER_WRITES.load(std::sync::atomic::Ordering::SeqCst),
                before + 1
            );
        }
        assert_eq!(
            ACTIVE_OWN_POWER_WRITES.load(std::sync::atomic::Ordering::SeqCst),
            before
        );
    }

    #[test]
    fn power_state_cache_invalidation_clears_slot() {
        assert!(POWER_STATE_TTL >= Duration::from_secs(30));
        invalidate_state_cache();
        assert!(POWER_STATE_CACHE.lock().unwrap().is_none());
    }

    #[test]
    fn turbo_raw_values_roundtrip() {
        use std::cell::Cell;
        for original in [
            TurboValues::new(3, 0, None),
            TurboValues::new(1, 2713, None),
            TurboValues::new(6, 4927, Some(4500)),
            TurboValues::new(0, 4187, Some(3900)),
        ] {
            let state = Cell::new(original);
            let write = |field: TurboField, v| {
                let mut cur = state.get();
                match field {
                    TurboField::Boost => cur.boost = v,
                    TurboField::Freq0 => cur.freq = v,
                    TurboField::Freq1 => cur.freq1 = Some(v),
                }
                state.set(cur);
                Ok(())
            };
            let target = TurboValues::from_mode("gaming", original.freq1.is_some()).unwrap();
            write_turbo_values(original, target, || Some(state.get()), write).unwrap();
            assert_eq!(state.get(), target);
            write_turbo_values(target, original, || Some(state.get()), write).unwrap();
            assert_eq!(state.get(), original);
        }
    }

    #[test]
    fn turbo_values_deserialize_legacy_and_hybrid_shapes() {
        let legacy: TurboValues = serde_json::from_str("[2, 3600]").unwrap();
        assert_eq!(legacy, TurboValues::new(2, 3600, None));

        let hybrid: TurboValues = serde_json::from_str("[2, 3600, 3600]").unwrap();
        assert_eq!(hybrid, TurboValues::new(2, 3600, Some(3600)));

        let hybrid_null: TurboValues = serde_json::from_str("[2, 3600, null]").unwrap();
        assert_eq!(hybrid_null, TurboValues::new(2, 3600, None));

        let serialized = serde_json::to_string(&hybrid).unwrap();
        assert_eq!(serialized, "[2,3600,3600]");
        assert_eq!(
            serde_json::from_str::<TurboValues>(&serialized).unwrap(),
            hybrid
        );

        assert!(serde_json::from_str::<TurboValues>("[2]").is_err());
        assert!(serde_json::from_str::<TurboValues>("[2, 3600, 3600, 1]").is_err());

        assert_eq!(
            resolve_autosaver_restore(
                TurboValues::new(0, 0, Some(4000)),
                TurboValues::new(2, 3600, None),
            ),
            Some(TurboValues::new(2, 3600, Some(4000)))
        );
        assert_eq!(
            resolve_autosaver_restore(
                TurboValues::new(0, 0, Some(0)),
                TurboValues::new(2, 3600, Some(3600)),
            ),
            Some(TurboValues::new(2, 3600, Some(3600)))
        );
        assert_eq!(
            resolve_autosaver_restore(
                TurboValues::new(0, 0, Some(2400)),
                TurboValues::new(2, 3600, Some(3600)),
            ),
            None
        );
    }

    #[test]
    fn turbo_write_compensates_only_a_known_partial_state() {
        use std::cell::Cell;
        let state = Cell::new(TurboValues::new(3, 3197, Some(3197)));
        let failed_f0 = write_turbo_values(
            state.get(),
            TurboValues::new(2, 0, Some(0)),
            || Some(state.get()),
            |field, value| match field {
                TurboField::Boost => {
                    let mut cur = state.get();
                    cur.boost = value;
                    state.set(cur);
                    Ok(())
                }
                TurboField::Freq0 => Err("frequency refused".into()),
                TurboField::Freq1 => panic!("should not reach freq1"),
            },
        );
        assert!(failed_f0.is_err());
        assert_eq!(state.get(), TurboValues::new(3, 3197, Some(3197)));

        let state = Cell::new(TurboValues::new(3, 3197, Some(3197)));
        let failed_f1 = write_turbo_values(
            state.get(),
            TurboValues::new(2, 0, Some(0)),
            || Some(state.get()),
            |field, value| {
                let mut cur = state.get();
                match field {
                    TurboField::Boost => cur.boost = value,
                    TurboField::Freq0 => cur.freq = value,
                    TurboField::Freq1 => return Err("freq1 refused".into()),
                }
                state.set(cur);
                Ok(())
            },
        );
        assert!(failed_f1.is_err());
        assert_eq!(state.get(), TurboValues::new(3, 3197, Some(3197)));

        assert!(write_turbo_values(
            state.get(),
            TurboValues::new(2, 0, Some(0)),
            || None,
            |_, _| panic!(),
        )
        .is_err());
        assert!(write_turbo_values(
            state.get(),
            TurboValues::new(2, 0, Some(0)),
            || Some(state.get()),
            |field, _| {
                assert_eq!(field, TurboField::Boost);
                state.set(TurboValues::new(4, 3333, Some(3333)));
                Ok(())
            },
        )
        .is_err());
        assert_eq!(state.get(), TurboValues::new(4, 3333, Some(3333)));

        assert!(write_turbo_values(
            state.get(),
            TurboValues::new(2, 0, None),
            || Some(state.get()),
            |_, _| panic!("must fail upfront"),
        )
        .is_err());
    }

    #[test]
    fn parses_optional_scheme_guid_safely() {
        assert_eq!(parse_optional_scheme_guid(None).unwrap(), None);
        assert_eq!(parse_optional_scheme_guid(Some("")).unwrap(), None);
        assert_eq!(parse_optional_scheme_guid(Some("   ")).unwrap(), None);
        let parsed = parse_optional_scheme_guid(Some(" {381B4222-F694-41F0-9685-FF5BB260DF2E} "))
            .unwrap()
            .unwrap();
        assert_eq!(
            parsed,
            GUID::from_u128(0x381b4222_f694_41f0_9685_ff5bb260df2e)
        );
        assert!(parse_optional_scheme_guid(Some("not-a-guid")).is_err());
    }
}