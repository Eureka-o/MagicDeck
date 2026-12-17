use crate::native::registry::{self, H_SUPER_KEY};
use crate::native::win32;
use serde::Serialize;
use std::ptr::null_mut;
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

fn read_power_value(subgroup: &GUID, setting: &GUID, dc: bool) -> Option<u32> {
    unsafe {
        let mut scheme_ptr: *mut GUID = null_mut();
        if PowerGetActiveScheme(None, &mut scheme_ptr).is_err() || scheme_ptr.is_null() {
            return None;
        }
        let mut val = 0u32;
        let ok = if dc {
            PowerReadDCValueIndex(None, Some(scheme_ptr), Some(subgroup), Some(setting), &mut val)
                == 0
        } else {
            PowerReadACValueIndex(None, Some(scheme_ptr), Some(subgroup), Some(setting), &mut val).0
                == 0
        };
        let _ = LocalFree(HLOCAL(scheme_ptr as *mut _));
        ok.then_some(val)
    }
}

fn write_power_value(
    subgroup: &GUID,
    setting: &GUID,
    ac: bool,
    dc: bool,
    value: u32,
) -> Result<(), String> {
    unsafe {
        let mut active_ptr: *mut GUID = null_mut();
        if PowerGetActiveScheme(None, &mut active_ptr).is_err() || active_ptr.is_null() {
            return Err("Could not read active power scheme".into());
        }
        let target_guid = *active_ptr;
        let _ = LocalFree(HLOCAL(active_ptr as *mut _));

        let mut err = 0u32;
        if ac {
            let e = PowerWriteACValueIndex(
                None,
                &target_guid,
                Some(subgroup),
                Some(setting),
                value,
            )
            .0;
            if e != 0 {
                err = e;
            }
        }
        if dc {
            let e = PowerWriteDCValueIndex(
                None,
                &target_guid,
                Some(subgroup),
                Some(setting),
                value,
            );
            if e != 0 {
                err = e;
            }
        }
        if err != 0 {
            return Err(format!("PowerWriteValueIndex failed: {err}"));
        }
        let _ = PowerSetActiveScheme(None, Some(&target_guid));
        Ok(())
    }
}

pub fn read_turbo_mode() -> String {
    let dc = !win32::get_power_state().plugged_in;
    let boost = read_power_value(&SUB_PROCESSOR, &PERFBOOSTMODE, dc).unwrap_or(2);
    let freq = read_power_value(&SUB_PROCESSOR, &PROCFREQMAX, dc).unwrap_or(0);
    decode_turbo_mode(boost, freq).to_string()
}

pub fn set_turbo_mode(mode: &str) -> Result<(), String> {
    let (boost, freq) = encode_turbo_mode(mode)?;
    let plugged = win32::get_power_state().plugged_in;
    write_power_value(&SUB_PROCESSOR, &PERFBOOSTMODE, plugged, !plugged, boost)?;
    write_power_value(&SUB_PROCESSOR, &PROCFREQMAX, plugged, !plugged, freq)?;
    let canonical = decode_turbo_mode(boost, freq);
    let _ = registry::write_hkcu_string(H_SUPER_KEY, "Power.TurboMode", Some(canonical));
    Ok(())
}

fn set_dc_turbo_mode_only(mode: &str) -> Result<(), String> {
    let (boost, freq) = encode_turbo_mode(mode)?;
    write_power_value(&SUB_PROCESSOR, &PERFBOOSTMODE, false, true, boost)?;
    write_power_value(&SUB_PROCESSOR, &PROCFREQMAX, false, true, freq)?;
    Ok(())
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
    Ok(())
}

pub fn read_battery_saver_threshold() -> u32 {
    read_power_value(&SUB_ENERGYSAVER, &ESBATTTHRESHOLD, true).unwrap_or(20)
}

pub fn set_battery_saver_threshold(percent: u32) -> Result<(), String> {
    let clamped = percent.min(100);
    write_power_value(&SUB_ENERGYSAVER, &ESBATTTHRESHOLD, false, true, clamped)?;
    let _ = registry::write_hkcu_dword(H_SUPER_KEY, "Power.BatterySaverThreshold", Some(clamped));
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
    let plugged = win32::get_power_state().plugged_in;
    let r_intel = write_power_value(
        &SUB_INTEL_GRAPHICS,
        &INTEL_GRAPHICS_PLAN,
        plugged,
        !plugged,
        intel_v,
    );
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
    let canonical = decode_igpu_mode(Some(intel_v), Some(amd_v));
    let _ = registry::write_hkcu_string(H_SUPER_KEY, "Power.IgpuMode", Some(canonical));
    Ok(())
}

pub fn read_adaptive_brightness() -> bool {
    let dc = !win32::get_power_state().plugged_in;
    read_power_value(&SUB_VIDEO, &ADAPTBRIGHT, dc).unwrap_or(0) != 0
}

pub fn set_adaptive_brightness(enabled: bool) -> Result<(), String> {
    let val = if enabled { 1u32 } else { 0u32 };
    let plugged = win32::get_power_state().plugged_in;
    write_power_value(&SUB_VIDEO, &ADAPTBRIGHT, plugged, !plugged, val)?;
    let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Display.AdaptiveBrightness", Some(enabled));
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
    Ok(())
}

/// Applies or reverts Extended Battery Auto-Saver on AC/DC transitions (DC index only).
pub fn handle_power_source_change(plugged_in: bool) {
    let enabled =
        registry::read_hkcu_flag(H_SUPER_KEY, "Power.AutoSaverEnabled").unwrap_or(false);
    if !enabled {
        return;
    }
    let disable_turbo =
        registry::read_hkcu_flag(H_SUPER_KEY, "Power.AutoSaverDisableTurbo").unwrap_or(true);
    let dim_delta =
        registry::read_hkcu_dword(H_SUPER_KEY, "Power.AutoSaverDimDelta").unwrap_or(20);
    let was_active =
        registry::read_hkcu_flag(H_SUPER_KEY, "Power.AutoSaverActive").unwrap_or(false);

    if !plugged_in && !was_active {
        if disable_turbo {
            let boost = read_power_value(&SUB_PROCESSOR, &PERFBOOSTMODE, true).unwrap_or(2);
            let freq = read_power_value(&SUB_PROCESSOR, &PROCFREQMAX, true).unwrap_or(0);
            let cur_turbo = decode_turbo_mode(boost, freq).to_string();
            let _ =
                registry::write_hkcu_string(H_SUPER_KEY, "Power.AutoSaverPrevTurbo", Some(&cur_turbo));
            if cur_turbo != "off" {
                let _ = set_dc_turbo_mode_only("off");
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
    } else if plugged_in && was_active {
        if let Some(prev_turbo) =
            registry::read_hkcu_string(H_SUPER_KEY, "Power.AutoSaverPrevTurbo")
        {
            let _ = set_dc_turbo_mode_only(&prev_turbo);
            let _ = registry::write_hkcu_string(H_SUPER_KEY, "Power.AutoSaverPrevTurbo", None);
        }
        if let Some(prev_b) =
            registry::read_hkcu_dword(H_SUPER_KEY, "Power.AutoSaverPrevBrightness")
        {
            let _ = crate::native::wmi::set_display_brightness((prev_b as u8).min(100));
            let _ = registry::write_hkcu_dword(H_SUPER_KEY, "Power.AutoSaverPrevBrightness", None);
        }
        let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Power.AutoSaverActive", Some(false));
    }
}

/// Switches built-in panel refresh rate on AC/DC transitions when `Display.AutoRate` is enabled.
pub fn apply_refresh_for_power_source(plugged_in: bool) -> Option<u32> {
    if registry::read_hkcu_flag(H_SUPER_KEY, "Display.AutoRate").unwrap_or(false) {
        if let Some(info) = win32::get_built_in_display_info() {
            let wanted = if plugged_in { info.highest_hz } else { 60 };
            if wanted > 0 {
                let _ = win32::set_built_in_refresh_rate(wanted);
                return Some(wanted);
            }
        }
    }
    None
}

pub fn read_state() -> PowerTuningState {
    PowerTuningState {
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_decodes_cpu_turbo_modes() {
        assert_eq!(encode_turbo_mode("full").unwrap(), (2, 0));
        assert_eq!(encode_turbo_mode("gaming").unwrap(), (2, GAMING_FREQ_CAP_MHZ));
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
}
