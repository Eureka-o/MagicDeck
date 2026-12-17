use crate::hardware::bios;
use crate::native::registry::{self, H_SUPER_KEY};
use crate::native::win32;
use serde::Serialize;
use std::sync::OnceLock;

/// Factory temperature grid from `HunterCampSmartFan.xml` (°C).
pub const CURVE_TEMPS_C: [u8; 10] = [74, 77, 80, 83, 86, 89, 92, 95, 98, 101];
/// Hardware safety floor (`MinPoint`) — prevents starving cooling under load.
pub const MIN_CURVE: [u8; 10] = [10, 10, 20, 20, 30, 30, 40, 50, 60, 70];
/// Factory default curve (`DefultPoint`).
pub const DEFAULT_CURVE: [u8; 10] = [10, 10, 20, 30, 40, 50, 60, 70, 80, 90];
pub const QUIET_CURVE: [u8; 10] = [10, 10, 20, 20, 30, 40, 50, 60, 70, 80];
pub const COOL_CURVE: [u8; 10] = [20, 25, 35, 45, 55, 65, 75, 85, 95, 100];

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CoolingState {
    pub supported: bool,
    pub custom_curve_supported: bool,
    pub fan_clean_supported: bool,
    pub fan_full: bool,
    pub fan_clean_active: bool,
    pub custom_curve_enabled: bool,
    pub curve_preset: String, // "default" | "quiet" | "cool" | "custom"
    pub curve_cpu: [u8; 10],
    pub curve_gpu: [u8; 10],
}

pub fn decode_support_flags(b19: u8, b08: u8) -> (bool, bool) {
    // Exact HNSDK_IsCostomFanSupport check: (reply[1] >> 3) & 1 != 0
    let custom_ok = (b19 & 0x08) != 0;
    // Exact HNSDK_IsFanCleanSupport check: reply[5] != 0
    let clean_ok = b08 != 0;
    (custom_ok || clean_ok, custom_ok)
}

/// Returns `(any_supported, custom_curve_supported, fan_clean_supported)`.
pub fn probe_support_detail() -> (bool, bool, bool) {
    static CACHE: OnceLock<(bool, bool, bool)> = OnceLock::new();
    *CACHE.get_or_init(|| {
        if !win32::is_elevated() {
            let cached = registry::read_hkcu_flag(H_SUPER_KEY, "Cooling.Supported").unwrap_or(false);
            let clean = registry::read_hkcu_flag(H_SUPER_KEY, "Cooling.FanCleanSupported").unwrap_or(false);
            return (cached, cached, clean);
        }
        let r19 = bios::try_run(bios::command(0x02, 0x19, &[]));
        let r08 = bios::try_run(bios::command(0x02, 0x08, &[]));
        let b19 = r19.as_deref().and_then(|r| bios::byte(r, 1)).unwrap_or(0);
        let b08 = r08.as_deref().and_then(|r| bios::byte(r, 5)).unwrap_or(0);
        let (supported, custom_ok) = decode_support_flags(b19, b08);
        let clean_ok = b08 != 0;
        crate::maintenance::logger::info(&format!(
            "Cooling probe: 02_19[1]=0x{b19:02X} (custom={custom_ok}), 02_08[5]=0x{b08:02X} (clean={clean_ok})"
        ));
        let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Cooling.Supported", Some(supported));
        let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Cooling.FanCleanSupported", Some(clean_ok));
        (supported, custom_ok, clean_ok)
    })
}

pub fn probe_support() -> (bool, bool) {
    let (s, c, _) = probe_support_detail();
    (s, c)
}

pub fn is_supported() -> bool {
    probe_support().0
}

pub fn sanitize_curve(mut pts: [u8; 10]) -> [u8; 10] {
    for i in 0..10 {
        let mut v = pts[i].clamp(MIN_CURVE[i], 100);
        if i > 0 && v < pts[i - 1] {
            v = pts[i - 1];
        }
        pts[i] = v;
    }
    pts
}

pub fn format_curve(pts: &[u8; 10]) -> String {
    pts.iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

pub fn parse_curve(s: &str) -> Option<[u8; 10]> {
    let vals: Vec<u8> = s
        .split(',')
        .filter_map(|p| p.trim().parse::<u8>().ok())
        .collect();
    if vals.len() != 10 {
        return None;
    }
    let mut arr = [0u8; 10];
    arr.copy_from_slice(&vals);
    Some(sanitize_curve(arr))
}

pub fn read_state() -> CoolingState {
    let (supported, custom_curve_supported, fan_clean_supported) = probe_support_detail();
    let fan_full = registry::read_hkcu_flag(H_SUPER_KEY, "Cooling.FanFull").unwrap_or(false);
    let fan_clean_active =
        registry::read_hkcu_flag(H_SUPER_KEY, "Cooling.FanClean").unwrap_or(false);
    let custom_curve_enabled =
        registry::read_hkcu_flag(H_SUPER_KEY, "Cooling.CustomCurve").unwrap_or(false);
    let curve_preset = registry::read_hkcu_string(H_SUPER_KEY, "Cooling.CurvePreset")
        .unwrap_or_else(|| "default".to_string());
    let curve_cpu = registry::read_hkcu_string(H_SUPER_KEY, "Cooling.CurveCpu")
        .and_then(|s| parse_curve(&s))
        .unwrap_or(DEFAULT_CURVE);
    let curve_gpu = registry::read_hkcu_string(H_SUPER_KEY, "Cooling.CurveGpu")
        .and_then(|s| parse_curve(&s))
        .unwrap_or(DEFAULT_CURVE);

    CoolingState {
        supported,
        custom_curve_supported,
        fan_clean_supported,
        fan_full,
        fan_clean_active,
        custom_curve_enabled,
        curve_preset,
        curve_cpu,
        curve_gpu,
    }
}

/// Starts or stops fan dust cleaning (`HNSDK_SetFanClean`: BIOS WMI `02 02 2D <0|1>`).
pub fn set_fan_clean(enable: bool) -> Result<(), String> {
    bios::run(bios::command(0x02, 0x02, &[0x2D, if enable { 1 } else { 0 }]))
        .map_err(|e| e.to_string())?;
    let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Cooling.FanClean", Some(enable));
    Ok(())
}

/// Enables or disables 100% Full-Speed Turbo fan (`02 1A 02 02 02 <0|1>`).
pub fn set_fan_full(enable: bool) -> Result<(), String> {
    bios::run(bios::command(
        0x02,
        0x1A,
        &[0x02, 0x02, 0x02, if enable { 1 } else { 0 }],
    ))
    .map_err(|e| e.to_string())?;
    let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Cooling.FanFull", Some(enable));
    // When turning Turbo off, restore custom curve if it was previously enabled
    if !enable && registry::read_hkcu_flag(H_SUPER_KEY, "Cooling.CustomCurve").unwrap_or(false)
    {
        let st = read_state();
        let _ = write_curve_to_bios(0, st.curve_cpu);
        let _ = write_curve_to_bios(1, st.curve_gpu);
        let _ = bios::run(bios::command(0x02, 0x1A, &[0x02, 1, 0x02, 0x02]));
    }
    Ok(())
}

/// Enables or disables user custom fan curve (`02 1A 02 <0|1> 02 02`).
pub fn set_custom_curve_enabled(enable: bool) -> Result<(), String> {
    if enable {
        let st = read_state();
        write_curve_to_bios(0, st.curve_cpu)?;
        let _ = write_curve_to_bios(1, st.curve_gpu);
    }
    bios::run(bios::command(
        0x02,
        0x1A,
        &[0x02, if enable { 1 } else { 0 }, 0x02, 0x02],
    ))
    .map_err(|e| e.to_string())?;
    let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Cooling.CustomCurve", Some(enable));
    if enable {
        let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Cooling.FanFull", Some(false));
    }
    Ok(())
}

pub(crate) fn build_curve_payload(fan_id: u8, pts: [u8; 10]) -> [u8; 13] {
    let safe = sanitize_curve(pts);
    let mut payload = [0u8; 13];
    payload[0] = 0x04;
    payload[1] = 0x11;
    payload[2] = fan_id;
    payload[3..13].copy_from_slice(&safe);
    payload
}

/// Writes 10-point curve for `fan_id` (`0` = CPU, `1` = GPU) via `04 11 <fan_id> <10 bytes>`.
fn write_curve_to_bios(fan_id: u8, pts: [u8; 10]) -> Result<(), String> {
    let payload = build_curve_payload(fan_id, pts);
    bios::run_bytes(&payload).map_err(|e| e.to_string())?;
    Ok(())
}

/// Applies a named curve preset (`"quiet" | "default" | "cool"`) to both CPU & GPU fans.
pub fn apply_curve_preset(preset: &str) -> Result<(), String> {
    let pts = match preset {
        "quiet" => QUIET_CURVE,
        "cool" => COOL_CURVE,
        _ => DEFAULT_CURVE,
    };
    let canonical = match preset {
        "quiet" => "quiet",
        "cool" => "cool",
        _ => "default",
    };
    let encoded = format_curve(&pts);
    let _ = registry::write_hkcu_string(H_SUPER_KEY, "Cooling.CurvePreset", Some(canonical));
    let _ = registry::write_hkcu_string(H_SUPER_KEY, "Cooling.CurveCpu", Some(&encoded));
    let _ = registry::write_hkcu_string(H_SUPER_KEY, "Cooling.CurveGpu", Some(&encoded));
    write_curve_to_bios(0, pts)?;
    let _ = write_curve_to_bios(1, pts);
    set_custom_curve_enabled(true)
}

/// Adjusts a single point (`idx` in `0..10`) for both CPU & GPU fans (clamped to `MIN_CURVE..=100`).
pub fn set_curve_point(idx: usize, value: u8) -> Result<(), String> {
    if idx >= 10 {
        return Err(format!("Invalid curve index: {idx}"));
    }
    let st = read_state();
    let mut pts = st.curve_cpu;
    pts[idx] = value;
    let safe = sanitize_curve(pts);
    let encoded = format_curve(&safe);
    let _ = registry::write_hkcu_string(H_SUPER_KEY, "Cooling.CurvePreset", Some("custom"));
    let _ = registry::write_hkcu_string(H_SUPER_KEY, "Cooling.CurveCpu", Some(&encoded));
    let _ = registry::write_hkcu_string(H_SUPER_KEY, "Cooling.CurveGpu", Some(&encoded));
    write_curve_to_bios(0, safe)?;
    let _ = write_curve_to_bios(1, safe);
    if st.custom_curve_enabled {
        let _ = bios::run(bios::command(0x02, 0x1A, &[0x02, 1, 0x02, 0x02]));
    }
    Ok(())
}

/// Re-applies saved custom curve on elevated startup (never auto-enables 100% turbo on boot).
pub fn apply_startup() {
    if !win32::is_elevated() || !is_supported() {
        return;
    }
    // Always reset FanFull flag on fresh boot so UI matches hardware state
    let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Cooling.FanFull", Some(false));
    let st = read_state();
    if st.custom_curve_enabled && st.custom_curve_supported {
        let _ = write_curve_to_bios(0, st.curve_cpu);
        let _ = write_curve_to_bios(1, st.curve_gpu);
        let _ = bios::run(bios::command(0x02, 0x1A, &[0x02, 1, 0x02, 0x02]));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_min_point_floor_and_monotonicity() {
        let dangerous = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(sanitize_curve(dangerous), MIN_CURVE);

        let non_mono = [50, 20, 30, 40, 40, 50, 60, 70, 80, 90];
        assert_eq!(sanitize_curve(non_mono), [50, 50, 50, 50, 50, 50, 60, 70, 80, 90]);

        let over_100 = [120, 150, 200, 255, 100, 100, 100, 100, 100, 100];
        assert_eq!(sanitize_curve(over_100), [100; 10]);
    }

    #[test]
    fn builtin_presets_are_safe_and_monotonic() {
        for preset in [MIN_CURVE, QUIET_CURVE, DEFAULT_CURVE, COOL_CURVE] {
            assert_eq!(sanitize_curve(preset), preset);
        }
        // Temperature grid is strictly ascending
        for w in CURVE_TEMPS_C.windows(2) {
            assert!(w[1] > w[0]);
        }
    }

    #[test]
    fn roundtrips_and_validates_curve_string() {
        let s = format_curve(&COOL_CURVE);
        assert_eq!(parse_curve(&s), Some(COOL_CURVE));
        // Whitespace and safety clamping during parse
        assert_eq!(parse_curve(" 0, 0, 0, 0, 0, 0, 0, 0, 0, 0 "), Some(MIN_CURVE));
        // Wrong length or invalid tokens
        assert_eq!(parse_curve("10,20,30"), None);
        assert_eq!(parse_curve("10,20,30,40,50,60,70,80,90,100,100"), None);
        assert_eq!(parse_curve("10,abc,20,30,40,50,60,70,80,90"), None);
        assert_eq!(parse_curve(""), None);
    }

    #[test]
    fn decodes_hnsdk_support_bitmasks() {
        // DarwinB BIOS 3.04: both zero -> unsupported
        assert_eq!(decode_support_flags(0x00, 0x00), (false, false));
        // Other bits in 02_19[1] without bit 3 (0x08) -> not custom fan
        assert_eq!(decode_support_flags(0xF7, 0x00), (false, false));
        // Bit 3 set -> custom fan supported
        assert_eq!(decode_support_flags(0x08, 0x00), (true, true));
        // Fan clean only (02_08[5] != 0) -> supported, but custom_curve_supported = false
        assert_eq!(decode_support_flags(0x00, 0x01), (true, false));
        // Both supported
        assert_eq!(decode_support_flags(0x08, 0x01), (true, true));
    }

    #[test]
    fn builds_13_byte_bios_curve_payload() {
        let payload = build_curve_payload(1, [0; 10]);
        assert_eq!(&payload[0..3], &[0x04, 0x11, 0x01]);
        assert_eq!(&payload[3..13], &MIN_CURVE);
    }
}
