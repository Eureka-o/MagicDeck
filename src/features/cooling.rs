use crate::hardware::{bios, sensors};
use crate::native::registry::{self, H_SUPER_KEY};
use crate::native::{win32, wmi};
use serde::{Deserialize, Serialize};
use std::sync::{Mutex, MutexGuard, OnceLock};

static COOLING_LOCK: Mutex<()> = Mutex::new(());
// Keep receipts and unfinished requests outside the exported preferences.
const RUNTIME: &str = r"Software\MagicDeck\CoolingRuntime";
const CONFIRMED: &str = "ConfirmedCurvesV1";
const PENDING: &str = "PendingCurvesV1";
const FULL: &str = "Cooling.FanFull";
const CLEAN: &str = "Cooling.FanClean";
const CUSTOM: &str = "Cooling.CustomCurve";

fn lock_local(lock: &Mutex<()>) -> MutexGuard<'_, ()> {
    lock.lock().unwrap_or_else(|e| e.into_inner())
}

fn with_cooling_lock<T>(work: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    if !win32::is_elevated() {
        return Err(bios::BiosError::NotElevated.to_string());
    }
    let _local = lock_local(&COOLING_LOCK);
    let _shared = crate::native::named_mutex::Guard::acquire(r"Global\MagicDeck_Cooling", 10_000)?;
    work()
}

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
    if !win32::is_elevated() {
        let cached = registry::read_hkcu_flag(H_SUPER_KEY, "Cooling.Supported").unwrap_or(false);
        let clean = registry::read_hkcu_flag(H_SUPER_KEY, "Cooling.FanCleanSupported");
        // Older builds only cached the union. It proves custom support only
        // when the clean feature was explicitly absent.
        let custom = registry::read_hkcu_flag(H_SUPER_KEY, "Cooling.CustomCurveSupported")
            .unwrap_or(cached && clean == Some(false));
        let clean = clean.unwrap_or(false);
        return (cached || custom || clean, custom, clean);
    }
    if let Some(&flags) = CACHE.get() {
        return flags;
    }
    let b19 = bios::try_run(bios::command(0x02, 0x19, &[])).and_then(|r| bios::byte(&r, 1));
    let b08 = bios::try_run(bios::command(0x02, 0x08, &[0])).and_then(|r| bios::byte(&r, 5));
    let (supported, custom_ok) = decode_support_flags(b19.unwrap_or(0), b08.unwrap_or(0));
    let clean_ok = b08.unwrap_or(0) != 0;
    // Do not permanently downgrade capabilities on a transient WMI failure.
    if let (Some(b19), Some(b08)) = (b19, b08) {
        crate::maintenance::logger::info(&format!(
            "Cooling probe: 02_19[1]=0x{b19:02X} (custom={custom_ok}), 02_08[5]=0x{b08:02X} (clean={clean_ok})"
        ));
        let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Cooling.Supported", Some(supported));
        let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Cooling.CustomCurveSupported", Some(custom_ok));
        let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Cooling.FanCleanSupported", Some(clean_ok));
        let _ = CACHE.set((supported, custom_ok, clean_ok));
    }
    (supported, custom_ok, clean_ok)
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
        .map(|p| p.trim().parse::<u8>())
        .collect::<Result<_, _>>()
        .ok()?;
    if vals.len() != 10 {
        return None;
    }
    let mut arr = [0u8; 10];
    arr.copy_from_slice(&vals);
    Some(sanitize_curve(arr))
}

pub fn read_state() -> CoolingState {
    let (supported, custom_curve_supported, fan_clean_supported) = probe_support_detail();
    let fan_full = registry::read_hkcu_flag(H_SUPER_KEY, FULL).unwrap_or(false);
    let fan_clean_active = registry::read_hkcu_flag(H_SUPER_KEY, CLEAN).unwrap_or(false);
    let custom_curve_enabled = registry::read_hkcu_flag(H_SUPER_KEY, CUSTOM).unwrap_or(false);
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FanWrite {
    Clean(bool),
    Full(bool),
    Custom(bool),
    Curve(u8, [u8; 10]),
}

fn write_fan(op: FanWrite) -> Result<(), String> {
    let result = match op {
        FanWrite::Clean(on) => bios::run(bios::command(0x02, 0x02, &[0x2D, u8::from(on)])),
        FanWrite::Full(on) => bios::run(bios::command(0x02, 0x1A, &[2, 2, 2, u8::from(on)])),
        FanWrite::Custom(on) => bios::run(bios::command(0x02, 0x1A, &[2, u8::from(on), 2, 2])),
        FanWrite::Curve(id, pts) => bios::run_bytes(&build_curve_payload(id, pts)),
    };
    result.map(|_| ()).map_err(|e| e.to_string())
}

// Startup and resume share one entry point. A volatile key survives another
// helper or tray restart, but not unloading the user hive. Keep the durable
// pending flags separate so losing the marker cannot resolve an unknown write.
fn new_turbo_session() -> Result<bool, String> {
    use crate::native::sys_util::wide;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, HKEY_CURRENT_USER, KEY_QUERY_VALUE, REG_CREATED_NEW_KEY,
        REG_OPTION_VOLATILE,
    };
    let path = wide(&format!(r"{H_SUPER_KEY}\CoolingTurboSession"));
    let mut key = null_mut();
    let mut disposition = 0;
    let result = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER, path.as_ptr(), 0, null(), REG_OPTION_VOLATILE,
            KEY_QUERY_VALUE, null(), &mut key, &mut disposition,
        )
    };
    if result != 0 {
        return Err(format!("Cannot check Turbo session: {result}"));
    }
    unsafe { RegCloseKey(key); }
    Ok(disposition == REG_CREATED_NEW_KEY)
}

// Runtime flag values are pending requests, separate from acknowledged UI values.
// A manual command can supersede an uncertain switch only once the BIOS accepts it.
fn set_switch_locked(name: &str, enable: bool, op: FanWrite) -> Result<(), String> {
    let prior = registry::read_hkcu_dword_checked(RUNTIME, name)?;
    registry::write_hkcu_flag(RUNTIME, name, Some(enable))?;
    let result = if op == FanWrite::Full(true) {
        new_turbo_session().and_then(|_| write_fan(op))
    } else {
        write_fan(op)
    };
    if let Err(e) = result {
        if !wmi::is_result_unknown(&e) {
            registry::write_hkcu_dword(RUNTIME, name, prior)
                .map_err(|err| format!("{e}. Cannot restore pending switch: {err}"))?;
        }
        return Err(e);
    }
    registry::write_hkcu_flag(H_SUPER_KEY, name, Some(enable))?;
    if op == FanWrite::Custom(false) {
        // An acknowledged return to firmware control supersedes any partial table.
        registry::write_hkcu_string(RUNTIME, CONFIRMED, None)?;
        registry::write_hkcu_string(RUNTIME, PENDING, None)?;
    }
    registry::write_hkcu_flag(RUNTIME, name, None)
}

pub fn set_fan_clean(enable: bool) -> Result<(), String> {
    with_cooling_lock(|| {
        if enable && !probe_support_detail().2 {
            return Err("Fan cleaning support is unconfirmed".into());
        }
        set_switch_locked(CLEAN, enable, FanWrite::Clean(enable))
    })
}

pub fn set_fan_full(enable: bool) -> Result<(), String> {
    with_cooling_lock(|| {
        if enable && !is_supported() {
            return Err("Fan control support is unconfirmed".into());
        }
        set_switch_locked(FULL, enable, FanWrite::Full(enable))?;
        if !enable {
            restore_saved_locked().map_err(|e| format!("Turbo off, curve restore failed: {e}"))?;
        }
        Ok(())
    })
}

pub fn set_custom_curve_enabled(enable: bool) -> Result<(), String> {
    with_cooling_lock(|| {
        if !enable {
            return set_switch_locked(CUSTOM, false, FanWrite::Custom(false));
        }
        apply_curves_locked(CurveRequest::Enable)
    })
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

// 02 08 is the indexed fan telemetry command used by hardware::sensors.
// A transport failure, malformed reply or unsubstantiated all-zero slot cannot
// establish that the machine has just one fan.
fn probe_dual_fan(
    mut read: impl FnMut(u64) -> Result<Vec<u8>, bios::BiosError>,
    previous_dual: bool,
) -> Result<bool, String> {
    let support = read(bios::command(2, 0x19, &[])).map_err(|e| e.to_string())?;
    if !matches!(support.as_slice(), [0, flags, ..] if decode_support_flags(*flags, 0).1) {
        return Err("Custom fan curve support is unconfirmed".into());
    }
    for id in [0, 1] {
        let reply = match read(bios::command(2, 8, &[id])) {
            Ok(reply) => reply,
            Err(bios::BiosError::Refused(1, _)) if id == 1 && !previous_dual => return Ok(false),
            Err(e) => return Err(format!("Cannot confirm fan {id}: {e}")),
        };
        let (Some(actual), Some(target)) = sensors::decode_fan(&reply) else {
            return Err(format!("Invalid fan {id} telemetry"));
        };
        if reply.first() != Some(&0) || target > 8000
            || (id == 1 && actual == 0 && target == 0 && !previous_dual)
        {
            return Err(format!("Fan {id} capability is unconfirmed"));
        }
    }
    Ok(true)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Curves {
    cpu: [u8; 10],
    gpu: Option<[u8; 10]>,
}

impl Curves {
    fn validated(raw: &str) -> Result<Self, String> {
        let curves: Self = serde_json::from_str(raw).map_err(|e| format!("Invalid curve receipt: {e}"))?;
        if sanitize_curve(curves.cpu) != curves.cpu
            || curves.gpu.is_some_and(|pts| sanitize_curve(pts) != pts)
        {
            return Err("Unsafe curve receipt".into());
        }
        Ok(curves)
    }
}

// No curve readback opcode is established. Only a complete BIOS-acknowledged
// transaction supplies a rollback table. UI defaults are never rollback data.
#[derive(Debug, Serialize)]
struct CurvePlan {
    previous: Option<Curves>,
    target: Curves,
    enable: bool,
}

impl CurvePlan {
    fn prepare(
        previous: Option<Curves>,
        active: bool,
        dual: bool,
        cpu: [u8; 10],
        gpu: [u8; 10],
        enable: bool,
    ) -> Result<Self, String> {
        if (active && previous.is_none()) || previous.is_some_and(|p| p.gpu.is_some() != dual) {
            return Err("No matching confirmed fan table. Turn off custom cooling first.".into());
        }
        Ok(Self {
            previous,
            target: Curves { cpu: sanitize_curve(cpu), gpu: dual.then(|| sanitize_curve(gpu)) },
            enable,
        })
    }

    // Write the intent before touching hardware. Only remove it on success or
    // a known failure with complete compensation. Never race a late COM write.
    fn execute(
        &self,
        mut write: impl FnMut(FanWrite) -> Result<(), String>,
        mut pending: impl FnMut(Option<&Self>) -> Result<(), String>,
        commit: impl FnOnce(&Curves) -> Result<(), String>,
    ) -> Result<(), String> {
        pending(Some(self))?;
        let mut written = 0;
        let result = (|| {
            if self.previous.is_none() {
                // First use: confirm firmware control before staging an inactive
                // table. Do not guess the contents of an old custom table.
                write(FanWrite::Custom(false))?;
            }
            write(FanWrite::Curve(0, self.target.cpu)).map_err(|e| format!("CPU fan: {e}"))?;
            written = 1;
            if let Some(gpu) = self.target.gpu {
                write(FanWrite::Curve(1, gpu)).map_err(|e| format!("GPU fan: {e}"))?;
                written = 2;
            }
            if self.enable {
                write(FanWrite::Custom(true)).map_err(|e| format!("Enable custom cooling: {e}"))?;
            }
            Ok::<(), String>(())
        })();
        if let Err(e) = result {
            if wmi::is_result_unknown(&e) {
                return Err(e);
            }
            if let Some(old) = self.previous {
                let mut failures = Vec::new();
                let channels = std::iter::once((0, old.cpu)).chain(old.gpu.map(|gpu| (1, gpu)));
                for (id, pts) in channels.rev().filter(|(id, _)| *id < written) {
                    if let Err(rollback) = write(FanWrite::Curve(id, pts)) {
                        failures.push(format!("fan {id}: {rollback}"));
                        if wmi::is_result_unknown(&rollback) {
                            break;
                        }
                    }
                }
                if !failures.is_empty() {
                    return Err(format!("{e}. Rollback failed: {}", failures.join(", ")));
                }
            }
            pending(None).map_err(|err| format!("{e}. Cannot clear pending curves: {err}"))?;
            if written > 0 && self.previous.is_none() {
                return Err(format!("{e}. Incomplete table left inactive under firmware control."));
            }
            return Err(e);
        }
        commit(&self.target)?;
        pending(None)
    }
}

fn record_pending(plan: Option<&CurvePlan>) -> Result<(), String> {
    let raw = plan.map(serde_json::to_string).transpose().map_err(|e| e.to_string())?;
    registry::write_hkcu_string(RUNTIME, PENDING, raw.as_deref())
}

enum CurveRequest {
    Restore,
    Enable,
    Preset(&'static str, [u8; 10]),
    Points([u8; 10]),
    Point(usize, u8),
}

fn saved_curve(name: &str) -> Result<Option<[u8; 10]>, String> {
    registry::read_hkcu_string_checked(H_SUPER_KEY, name)?
        .map(|s| parse_curve(&s).ok_or_else(|| format!("Invalid saved {name}")))
        .transpose()
}

fn apply_curves_locked(request: CurveRequest) -> Result<(), String> {
    let automatic = matches!(request, CurveRequest::Restore);
    let flag = |name| registry::read_hkcu_dword_checked(H_SUPER_KEY, name)
        .map(|v| v.unwrap_or(0) != 0);
    let active = flag(CUSTOM)?;
    let manual_override = flag(FULL)? || flag(CLEAN)?;
    if automatic && (!active || manual_override) {
        return Ok(());
    }
    if manual_override {
        return Err("Stop Turbo and fan cleaning before changing curves".into());
    }
    for name in [FULL, CLEAN, CUSTOM] {
        if registry::read_hkcu_dword_checked(RUNTIME, name)?.is_some() {
            return Err(wmi::result_unknown(format!("Confirm {name} before changing curves")));
        }
    }
    if registry::read_hkcu_string_checked(RUNTIME, PENDING)?.is_some() {
        return Err(wmi::result_unknown("Turn off custom cooling to confirm firmware control first"));
    }
    let previous = registry::read_hkcu_string_checked(RUNTIME, CONFIRMED)?
        .as_deref().map(Curves::validated).transpose()?;
    let saved_cpu = saved_curve("Cooling.CurveCpu")?;
    let saved_gpu = saved_curve("Cooling.CurveGpu")?;
    if let Some(old) = previous {
        if Some(old.cpu) != saved_cpu || (old.gpu.is_some() && old.gpu != saved_gpu) {
            return Err("Saved and confirmed fan curves differ. Turn off custom cooling first.".into());
        }
    }
    let (cpu, gpu, preset, enable) = match request {
        CurveRequest::Restore | CurveRequest::Enable => {
            // Defaults may be requested on first use, never as a recovery baseline.
            let preset = registry::read_hkcu_string_checked(H_SUPER_KEY, "Cooling.CurvePreset")?
                .unwrap_or_else(|| "default".into());
            (saved_cpu.unwrap_or(DEFAULT_CURVE), saved_gpu.unwrap_or(DEFAULT_CURVE), preset, true)
        }
        CurveRequest::Preset(name, pts) => (pts, pts, name.into(), true),
        CurveRequest::Points(pts) => (pts, pts, "custom".into(), active),
        CurveRequest::Point(idx, value) => {
            let mut pts = saved_cpu.unwrap_or(DEFAULT_CURVE);
            pts[idx] = value;
            (pts, pts, "custom".into(), active)
        }
    };
    let dual = probe_dual_fan(bios::run, previous.is_some_and(|c| c.gpu.is_some()))?;
    let plan = CurvePlan::prepare(previous, active, dual, cpu, gpu, enable)?;
    plan.execute(write_fan, record_pending, |accepted| {
        if automatic {
            return Ok(());
        }
        // Keep the linked editor preference on single-fan machines. Only the
        // receipt records which channels were actually written.
        let receipt = serde_json::to_string(accepted).map_err(|e| e.to_string())?;
        let cpu_text = format_curve(&accepted.cpu);
        let gpu_text = format_curve(&sanitize_curve(gpu));
        registry::write_hkcu_string(H_SUPER_KEY, "Cooling.CurveCpu", Some(&cpu_text))?;
        registry::write_hkcu_string(H_SUPER_KEY, "Cooling.CurveGpu", Some(&gpu_text))?;
        registry::write_hkcu_string(H_SUPER_KEY, "Cooling.CurvePreset", Some(&preset))?;
        if enable {
            registry::write_hkcu_flag(H_SUPER_KEY, CUSTOM, Some(true))?;
            registry::write_hkcu_flag(H_SUPER_KEY, FULL, Some(false))?;
        }
        registry::write_hkcu_string(RUNTIME, CONFIRMED, Some(&receipt))
    })
}

pub fn apply_curve_preset(preset: &str) -> Result<(), String> {
    let request = match preset {
        "quiet" => CurveRequest::Preset("quiet", QUIET_CURVE),
        "cool" => CurveRequest::Preset("cool", COOL_CURVE),
        _ => CurveRequest::Preset("default", DEFAULT_CURVE),
    };
    with_cooling_lock(|| apply_curves_locked(request))
}

pub fn set_curve_points(pts: [u8; 10]) -> Result<(), String> {
    with_cooling_lock(|| apply_curves_locked(CurveRequest::Points(pts)))
}

pub fn set_curve_point(idx: usize, value: u8) -> Result<(), String> {
    if idx >= 10 {
        return Err(format!("Invalid curve index: {idx}"));
    }
    with_cooling_lock(|| apply_curves_locked(CurveRequest::Point(idx, value)))
}

fn restore_saved_locked() -> Result<(), String> {
    apply_curves_locked(CurveRequest::Restore)
}

/// Also called on resume. Do not erase a manual Turbo/cleaning request or
/// automatically replay an incomplete transaction.
pub fn apply_startup() {
    if !win32::is_elevated() {
        return;
    }
    if let Err(e) = with_cooling_lock(|| {
        if registry::read_hkcu_dword_checked(H_SUPER_KEY, FULL)? == Some(1)
            && registry::read_hkcu_dword_checked(RUNTIME, FULL)?.is_none()
            && new_turbo_session()?
        {
            registry::write_hkcu_flag(H_SUPER_KEY, FULL, Some(false))?;
        }
        restore_saved_locked()
    }) {
        crate::maintenance::logger::warn(&format!("Cooling startup curve restore skipped: {e}"));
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
        assert_eq!(parse_curve("10,abc,20,30,40,50,60,70,80,90,100"), None);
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

    #[test]
    fn sanitize_is_idempotent() {
        let raw = [5, 80, 10, 40, 200, 30, 50, 45, 99, 60];
        let once = sanitize_curve(raw);
        let twice = sanitize_curve(once);
        assert_eq!(once, twice);
        for i in 0..10 {
            assert!(once[i] >= MIN_CURVE[i] && once[i] <= 100);
            if i > 0 {
                assert!(once[i] >= once[i - 1]);
            }
        }
    }

    #[test]
    fn cooling_lock_recovers_from_actual_poison() {
        let lock = Mutex::new(());
        let poisoned = std::panic::catch_unwind(|| {
            let _guard = lock_local(&lock);
            panic!("simulated interrupted fan operation");
        });
        assert!(poisoned.is_err());
        assert!(lock.is_poisoned());
        let recovered = lock_local(&lock);
        assert!(matches!(lock.try_lock(), Err(std::sync::TryLockError::WouldBlock)));
        drop(recovered);
        drop(lock_local(&lock));
    }

    #[test]
    fn second_channel_requires_indexed_evidence_and_no_silent_downgrade() {
        let check = |second: Result<Vec<u8>, bios::BiosError>, prior| {
            let mut commands = Vec::new();
            let result = probe_dual_fan(|cmd| {
                commands.push(cmd);
                match cmd {
                    0x1902 => Ok(vec![0, 8]),
                    0x0802 => Ok(vec![0, 0x60, 9, 0x28, 10]),
                    0x010802 => second.clone(),
                    _ => panic!("unexpected probe"),
                }
            }, prior);
            assert_eq!(commands, [0x1902, 0x0802, 0x010802]);
            result
        };
        let refused = Err(bios::BiosError::Refused(1, 0x010802));
        assert_eq!(check(refused.clone(), false), Ok(false));
        assert!(check(refused, true).is_err());
        assert_eq!(check(Ok(vec![0, 0, 0, 0x28, 10]), false), Ok(true));
        assert_eq!(check(Ok(vec![0; 5]), true), Ok(true));
        for reply in [vec![0; 5], vec![0; 3], vec![0, 255, 255, 0, 0], vec![0, 1, 0, 255, 255]] {
            assert!(check(Ok(reply), false).is_err());
        }
        assert!(check(Err(bios::BiosError::Transport("offline".into())), false).is_err());
        assert!(probe_dual_fan(|_| Ok(vec![0, 0]), false).is_err());
    }

    const OLD: Curves = Curves { cpu: QUIET_CURVE, gpu: Some(DEFAULT_CURVE) };

    #[test]
    fn missing_invalid_and_mismatched_baselines_cannot_replace_an_active_table() {
        assert!(CurvePlan::prepare(None, true, true, COOL_CURVE, COOL_CURVE, true).is_err());
        assert!(CurvePlan::prepare(Some(OLD), true, false, COOL_CURVE, COOL_CURVE, true).is_err());
        assert!(Curves::validated("{}").is_err());
        let unsafe_table = Curves { cpu: [0; 10], ..OLD };
        assert!(Curves::validated(&serde_json::to_string(&unsafe_table).unwrap()).is_err());
        assert_eq!(Curves::validated(&serde_json::to_string(&OLD).unwrap()).unwrap(), OLD);
    }

    fn dual_plan() -> CurvePlan {
        CurvePlan::prepare(Some(OLD), true, true, COOL_CURVE, COOL_CURVE, true).unwrap()
    }

    fn fail_steps(failures: &[(usize, String)]) -> (Vec<FanWrite>, bool, String) {
        let mut calls = Vec::new();
        let mut pending = false;
        let error = dual_plan().execute(
            |op| {
                calls.push(op);
                match failures.iter().find(|(n, _)| *n == calls.len()) {
                    Some((_, e)) => Err(e.clone()),
                    None => Ok(()),
                }
            },
            |intent| {
                pending = intent.is_some();
                Ok(())
            },
            |_| panic!("published failed curve"),
        ).unwrap_err();
        (calls, pending, error)
    }

    #[test]
    fn definite_failures_compensate_only_acknowledged_channels_in_reverse_order() {
        use FanWrite::*;
        let cpu = Curve(0, COOL_CURVE);
        let gpu = Curve(1, COOL_CURVE);
        for (step, expected) in [
            (1, vec![cpu]),
            (2, vec![cpu, gpu, Curve(0, QUIET_CURVE)]),
            (3, vec![cpu, gpu, Custom(true), Curve(1, DEFAULT_CURVE), Curve(0, QUIET_CURVE)]),
        ] {
            let (calls, pending, err) = fail_steps(&[(step, "refused".into())]);
            assert_eq!(calls, expected);
            assert!(!pending);
            assert!(err.contains("refused"));
        }
    }

    #[test]
    fn ambiguous_writes_and_failed_rollback_keep_the_intent() {
        for step in 1..=3 {
            let (calls, pending, e) = fail_steps(&[(step, wmi::result_unknown("lost reply"))]);
            assert_eq!(calls.len(), step);
            assert!(pending && wmi::is_result_unknown(&e));
        }
        let (calls, pending, e) = fail_steps(&[(2, "refused".into()), (3, "busy".into())]);
        assert_eq!(calls.len(), 3);
        assert!(pending && e.contains("refused") && e.contains("Rollback") && e.contains("busy"));
        let (calls, pending, e) = fail_steps(&[(3, "refused".into()), (4, wmi::result_unknown("late"))]);
        assert_eq!(calls.len(), 4);
        assert!(pending && wmi::is_result_unknown(&e));
    }

    #[test]
    fn first_use_confirms_firmware_control_and_never_writes_an_absent_channel() {
        let plan = CurvePlan::prepare(None, false, false, [0; 10], COOL_CURVE, true).unwrap();
        let mut calls = Vec::new();
        let mut pending = Vec::new();
        let mut receipt = None;
        plan.execute(
            |op| { calls.push(op); Ok(()) },
            |intent| { pending.push(intent.is_some()); Ok(()) },
            |accepted| { receipt = Some(*accepted); Ok(()) },
        ).unwrap();
        assert_eq!(calls, [FanWrite::Custom(false), FanWrite::Curve(0, MIN_CURVE), FanWrite::Custom(true)]);
        assert_eq!(pending, [true, false]);
        assert_eq!(receipt, Some(Curves { cpu: MIN_CURVE, gpu: None }));
    }

    #[test]
    fn first_use_never_activates_a_partial_table_or_rolls_back_to_defaults() {
        let plan = CurvePlan::prepare(None, false, true, QUIET_CURVE, COOL_CURVE, true).unwrap();
        for fail_at in [1, 3] {
            let mut calls = Vec::new();
            let mut pending = false;
            let result = plan.execute(
                |op| {
                    calls.push(op);
                    if calls.len() == fail_at { Err("refused".into()) } else { Ok(()) }
                },
                |intent| { pending = intent.is_some(); Ok(()) },
                |_| panic!("published incomplete table"),
            );
            assert!(result.is_err() && !pending);
            assert_eq!(calls[0], FanWrite::Custom(false));
            assert_eq!(calls.len(), fail_at);
            assert!(!calls.contains(&FanWrite::Custom(true)));
        }
    }

    #[test]
    fn durable_intent_precedes_writes_and_survives_preference_failure() {
        let plan = dual_plan();
        assert!(plan.execute(
            |_| panic!("wrote before journaling"),
            |_| Err("cannot journal".into()),
            |_| panic!("committed"),
        ).is_err());
        let mut pending = false;
        let result = plan.execute(
            |_| Ok(()),
            |intent| { pending = intent.is_some(); Ok(()) },
            |_| Err("cannot persist".into()),
        );
        assert!(pending && result.is_err());
    }
}
