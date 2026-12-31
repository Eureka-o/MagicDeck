use crate::features::{charge_limit, keyboard_light, performance_mode};
use crate::hardware::{bios, specs};
use crate::native::win32;
use serde::Serialize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MAX_PLAUSIBLE_RPM: u16 = 8000;
const CPU_ZONE: u8 = 0x00;
const BATTERY_ZONE: u8 = 0x0E;
const SENSOR_CACHE_TTL: Duration = Duration::from_millis(1200);

static SENSOR_CACHE: Mutex<Option<(SensorSnapshot, Instant)>> = Mutex::new(None);
static FULL_CACHE_EPOCH: AtomicU64 = AtomicU64::new(0);
// Keep partial telemetry independent of the full EC/control-state cache.
static DASHBOARD_CACHE: Mutex<Option<(SensorSnapshot, Instant)>> = Mutex::new(None);
static TOOLTIP_CACHE: Mutex<Option<(SensorSnapshot, Instant)>> = Mutex::new(None);
static HUD_SENSOR_CACHE: Mutex<Option<(HudSensorRequest, SensorSnapshot, Instant)>> =
    Mutex::new(None);
static LAST_LIGHT_WRITTEN: Mutex<Option<String>> = Mutex::new(None);
static LAST_CHARGE_WRITTEN: Mutex<Option<String>> = Mutex::new(None);

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SensorSnapshot {
    pub elevated: bool,
    pub fan1_rpm: Option<u16>,
    pub fan2_rpm: Option<u16>,
    pub fan1_target_rpm: Option<u16>,
    pub fan2_target_rpm: Option<u16>,
    pub cpu_temp_c: Option<u8>,
    pub cpu_load_pct: Option<u8>,
    pub battery_temp_c: Option<u8>,
    pub gpu_temp_c: Option<u32>,
    pub gpu_mem_temp_c: Option<u32>,
    pub gpu_load_pct: Option<u8>,
    pub gpu_power_w: Option<f32>,
    pub gpu_clock_mhz: Option<u32>,
    pub gpu_mem_clock_mhz: Option<u32>,
    pub gpu_mem_used_mb: Option<u32>,
    pub gpu_mem_total_mb: Option<u32>,
    pub dgpu_power_state: String,
    pub mem_load_pct: Option<u8>,
    pub mem_used_gb: f32,
    pub mem_total_gb: f32,
    pub keyboard_light: Option<String>,
    pub charge_start: Option<u8>,
    pub charge_end: Option<u8>,
    pub performance_mode: Option<String>,
    pub charger_watts: Option<u16>,
}

pub fn decode_fan(reply: &[u8]) -> (Option<u16>, Option<u16>) {
    let actual = bios::word(reply, 1).filter(|&rpm| rpm <= MAX_PLAUSIBLE_RPM);
    let target = bios::word(reply, 3);
    (actual, target)
}

fn read_fan(index: u8) -> (Option<u16>, Option<u16>) {
    bios::try_run(bios::command(0x02, 0x08, &[index]))
        .map(|r| decode_fan(&r))
        .unwrap_or((None, None))
}

fn read_temperature(zone: u8) -> Option<u8> {
    bios::try_run(bios::command(0x02, 0x02, &[zone])).and_then(|r| bios::byte(&r, 2))
}

pub fn decode_charger_watts(reply: &[u8]) -> Option<u16> {
    bios::word(reply, 1)
        .filter(|&v| (5..=400).contains(&v))
        .or_else(|| {
            bios::byte(reply, 1)
                .map(u16::from)
                .filter(|&v| (5..=250).contains(&v))
        })
}

fn read_charger_watts() -> Option<u16> {
    if !win32::get_power_state().plugged_in {
        return None;
    }
    let mut best: Option<u16> = None;
    for slot in [0x00u8, 0x01, 0x10, 0x11] {
        if let Some(reply) = bios::try_run(bios::command(0x02, 0x09, &[slot])) {
            if let Some(v) = decode_charger_watts(&reply) {
                best = Some(best.map_or(v, |prev| prev.max(v)));
            }
        }
    }
    best
}

/// Resolves discrete-GPU-only telemetry without ever mixing in iGPU utilization.
pub fn resolve_dgpu_telemetry(
    dgpu_state: win32::DgpuPowerState,
    pdh_dgpu_load: Option<f32>,
    nvml_tel: &win32::NvidiaGpuTelemetry,
) -> (Option<u8>, Option<u32>, Option<f32>, Option<u32>) {
    if matches!(
        dgpu_state,
        win32::DgpuPowerState::Sleeping | win32::DgpuPowerState::NotPresent
    ) {
        return (None, None, None, None);
    }
    let load_pct = pdh_dgpu_load
        .map(|d| d.round().clamp(0.0, 100.0) as u8)
        .or(nvml_tel.util_pct);
    (
        load_pct,
        nvml_tel.temp_c,
        nvml_tel.power_w,
        nvml_tel.clock_mhz,
    )
}

/// Explicit settings refreshes invalidate the full readback cache without
/// disturbing HUD/dashboard samples. An older in-flight scan must not refill
/// the full cache after an explicit refresh has invalidated it.
pub fn invalidate_full_cache() {
    if let Ok(mut cache) = SENSOR_CACHE.lock() {
        FULL_CACHE_EPOCH.fetch_add(1, Ordering::AcqRel);
        *cache = None;
    } else {
        FULL_CACHE_EPOCH.fetch_add(1, Ordering::AcqRel);
    }
}

fn remember_full(snapshot: &SensorSnapshot, epoch: u64) {
    if let Ok(mut cache) = SENSOR_CACHE.lock() {
        if FULL_CACHE_EPOCH.load(Ordering::Acquire) == epoch {
            *cache = Some((snapshot.clone(), Instant::now()));
        }
    }
}

pub fn read_all() -> SensorSnapshot {
    let epoch = FULL_CACHE_EPOCH.load(Ordering::Acquire);
    if let Ok(g) = SENSOR_CACHE.lock() {
        if let Some((ref snap, at)) = *g {
            if at.elapsed() < SENSOR_CACHE_TTL {
                return snap.clone();
            }
        }
    }
    let elevated = win32::is_elevated();
    let dgpu_state = win32::read_dgpu_power_state();
    let dgpu_power_state = dgpu_state.as_str().to_string();
    let dgpu_inactive = matches!(
        dgpu_state,
        win32::DgpuPowerState::Sleeping | win32::DgpuPowerState::NotPresent
    );
    let mut gpu_tel = if dgpu_inactive {
        win32::NvidiaGpuTelemetry::default()
    } else {
        win32::read_nvidia_gpu_telemetry()
    };
    if !dgpu_inactive && gpu_tel.temp_c.is_none() {
        gpu_tel.temp_c = specs::read_gpu_temp();
    }
    let pdh_dgpu_load = if dgpu_inactive {
        crate::hardware::gpu_load::release_gpu_pdh();
        None
    } else if gpu_tel.util_pct.is_none() {
        crate::hardware::gpu_load::sample_gpu_load_pct()
    } else {
        None
    };
    let (gpu_load_pct, gpu_temp_c, gpu_power_w, gpu_clock_mhz) =
        resolve_dgpu_telemetry(dgpu_state, pdh_dgpu_load, &gpu_tel);
    let cpu_load_pct = win32::read_cpu_load_percent();
    let (mem_load_pct, mem_used_gb, mem_total_gb) = match win32::read_ram_stats() {
        Some((p, u, tot)) => (Some(p), u, tot),
        None => (None, 0.0, 0.0),
    };
    if !elevated {
        let snap = SensorSnapshot {
            elevated,
            cpu_load_pct,
            gpu_temp_c,
            gpu_mem_temp_c: gpu_tel.mem_temp_c,
            gpu_load_pct,
            gpu_power_w,
            gpu_clock_mhz,
            gpu_mem_clock_mhz: gpu_tel.mem_clock_mhz,
            gpu_mem_used_mb: gpu_tel.mem_used_mb,
            gpu_mem_total_mb: gpu_tel.mem_total_mb,
            dgpu_power_state,
            mem_load_pct,
            mem_used_gb,
            mem_total_gb,
            ..Default::default()
        };
        remember_full(&snap, epoch);
        return snap;
    }

    let (fan1_rpm, fan1_target_rpm) = read_fan(0);
    let (fan2_rpm, fan2_target_rpm) = read_fan(1);
    let (charge_start, charge_end) = charge_limit::read_ec_window();
    let light = keyboard_light::read_effective_mode();
    let perf = performance_mode::sync_from_bios();

    if let Some(ref l) = light {
        let changed = LAST_LIGHT_WRITTEN
            .lock()
            .ok()
            .is_some_and(|prev| prev.as_deref() != Some(l.as_str()));
        if changed {
            let _ = crate::native::registry::write_hkcu_string(
                crate::native::registry::H_SUPER_KEY,
                "Light.Current",
                Some(l),
            );
            if let Ok(mut prev) = LAST_LIGHT_WRITTEN.lock() {
                *prev = Some(l.clone());
            }
        }
    }
    if let (Some(s), Some(e)) = (charge_start, charge_end) {
        let label = charge_limit::from_range(s, e)
            .map(str::to_string)
            .or_else(|| {
                charge_limit::validate_custom_range(s, e)
                    .ok()
                    .map(|(cs, ce)| format!("Custom:{cs}-{ce}"))
            });
        if let Some(val) = label {
            let changed = LAST_CHARGE_WRITTEN
                .lock()
                .ok()
                .is_some_and(|prev| prev.as_deref() != Some(val.as_str()));
            if changed {
                let _ = crate::native::registry::write_hkcu_string(
                    crate::native::registry::H_SUPER_KEY,
                    "Charge.Current",
                    Some(&val),
                );
                if let Ok(mut prev) = LAST_CHARGE_WRITTEN.lock() {
                    *prev = Some(val);
                }
            }
        }
    }

    let snap = SensorSnapshot {
        elevated,
        fan1_rpm,
        fan2_rpm,
        fan1_target_rpm,
        fan2_target_rpm,
        cpu_temp_c: read_temperature(CPU_ZONE).filter(|&t| t > 0 && t < 125),
        cpu_load_pct,
        battery_temp_c: read_temperature(BATTERY_ZONE).filter(|&t| t > 0 && t < 125),
        gpu_temp_c,
        gpu_mem_temp_c: if dgpu_inactive {
            None
        } else {
            gpu_tel.mem_temp_c
        },
        gpu_load_pct,
        gpu_power_w,
        gpu_clock_mhz,
        gpu_mem_clock_mhz: gpu_tel.mem_clock_mhz,
        gpu_mem_used_mb: gpu_tel.mem_used_mb,
        gpu_mem_total_mb: gpu_tel.mem_total_mb,
        dgpu_power_state,
        mem_load_pct,
        mem_used_gb,
        mem_total_gb,
        keyboard_light: light,
        charge_start,
        charge_end,
        performance_mode: perf,
        charger_watts: read_charger_watts(),
    };
    remember_full(&snap, epoch);
    snap
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct HudSensorRequest {
    pub cpu_load: bool,
    pub cpu_ec_temp: bool,
    pub gpu: bool,
    pub gpu_load: bool,
    pub gpu_temp: bool,
    pub ram: bool,
}

impl HudSensorRequest {
    pub(crate) fn is_empty(self) -> bool {
        self == Self::default()
    }
}

/// Read the requested telemetry groups without any control-state reads/syncs.
/// NVIDIA telemetry is presently a grouped NVML read, but the PDH and
/// temperature-fallback APIs are only invoked for the selected GPU metrics.
fn sample_subset(
    request: HudSensorRequest,
    read_fans: bool,
    read_power_extras: bool,
) -> SensorSnapshot {
    let mut snap = SensorSnapshot::default();
    if read_fans || read_power_extras || request.cpu_ec_temp {
        snap.elevated = win32::is_elevated();
    }
    if request.cpu_load {
        snap.cpu_load_pct = win32::read_cpu_load_percent();
    }
    if request.cpu_ec_temp && snap.elevated {
        snap.cpu_temp_c = read_temperature(CPU_ZONE).filter(|&t| t > 0 && t < 125);
    }
    if request.ram {
        if let Some((pct, used, total)) = win32::read_ram_stats() {
            snap.mem_load_pct = Some(pct);
            snap.mem_used_gb = used;
            snap.mem_total_gb = total;
        }
    }
    if request.gpu {
        let state = win32::read_dgpu_power_state();
        snap.dgpu_power_state = state.as_str().to_string();
        if matches!(
            state,
            win32::DgpuPowerState::Sleeping | win32::DgpuPowerState::NotPresent
        ) {
            // Respect dGPU D3/sleep; no telemetry read should wake it.
            crate::hardware::gpu_load::release_gpu_pdh();
        } else {
            let mut tel = win32::read_nvidia_gpu_telemetry();
            if request.gpu_temp && tel.temp_c.is_none() {
                tel.temp_c = specs::read_gpu_temp();
            }
            let pdh = if request.gpu_load && tel.util_pct.is_none() {
                crate::hardware::gpu_load::sample_gpu_load_pct()
            } else {
                None
            };
            let (load, temp, power, clock) = resolve_dgpu_telemetry(state, pdh, &tel);
            snap.gpu_load_pct = load;
            snap.gpu_temp_c = temp;
            snap.gpu_power_w = power;
            snap.gpu_clock_mhz = clock;
            snap.gpu_mem_temp_c = tel.mem_temp_c;
            snap.gpu_mem_clock_mhz = tel.mem_clock_mhz;
            snap.gpu_mem_used_mb = tel.mem_used_mb;
            snap.gpu_mem_total_mb = tel.mem_total_mb;
        }
    }
    if read_fans && snap.elevated {
        (snap.fan1_rpm, snap.fan1_target_rpm) = read_fan(0);
        (snap.fan2_rpm, snap.fan2_target_rpm) = read_fan(1);
    }
    if read_power_extras && snap.elevated {
        snap.battery_temp_c = read_temperature(BATTERY_ZONE).filter(|&t| t > 0 && t < 125);
        snap.charger_watts = read_charger_watts();
    }
    snap
}

/// Fast dashboard snapshot: live CPU/GPU/RAM/fan/temperature/charger values
/// only. No charge-window, keyboard-light or performance-mode readback and
/// no registry synchronization. Settings fields are intentionally absent.
pub fn read_dashboard() -> SensorSnapshot {
    if let Ok(cache) = DASHBOARD_CACHE.lock() {
        if let Some((snapshot, at)) = cache.as_ref() {
            if at.elapsed() < SENSOR_CACHE_TTL {
                return snapshot.clone();
            }
        }
    }
    let snap = sample_subset(
        HudSensorRequest {
            cpu_load: true,
            cpu_ec_temp: true,
            gpu: true,
            gpu_load: true,
            gpu_temp: true,
            ram: true,
        },
        true,
        true,
    );
    if let Ok(mut cache) = DASHBOARD_CACHE.lock() {
        *cache = Some((snap.clone(), Instant::now()));
    }
    snap
}

fn merge_fresh_hud_into_tooltip(
    hud_req: HudSensorRequest,
    hud_snap: &SensorSnapshot,
    target_req: &mut HudSensorRequest,
    out: &mut SensorSnapshot,
) {
    if hud_req.cpu_load && target_req.cpu_load {
        out.cpu_load_pct = hud_snap.cpu_load_pct;
        target_req.cpu_load = false;
    }
    if hud_req.cpu_ec_temp && target_req.cpu_ec_temp {
        out.elevated |= hud_snap.elevated;
        out.cpu_temp_c = hud_snap.cpu_temp_c;
        target_req.cpu_ec_temp = false;
    }
    if hud_req.gpu && target_req.gpu {
        let covers_load = !target_req.gpu_load || hud_req.gpu_load;
        let covers_temp = !target_req.gpu_temp || hud_req.gpu_temp;
        // NVML telemetry is grouped; always reuse already-sampled fields when HUD read GPU.
        out.dgpu_power_state = hud_snap.dgpu_power_state.clone();
        out.gpu_mem_temp_c = hud_snap.gpu_mem_temp_c;
        out.gpu_power_w = hud_snap.gpu_power_w;
        out.gpu_clock_mhz = hud_snap.gpu_clock_mhz;
        out.gpu_mem_clock_mhz = hud_snap.gpu_mem_clock_mhz;
        out.gpu_mem_used_mb = hud_snap.gpu_mem_used_mb;
        out.gpu_mem_total_mb = hud_snap.gpu_mem_total_mb;
        if covers_load && covers_temp {
            out.gpu_load_pct = hud_snap.gpu_load_pct;
            out.gpu_temp_c = hud_snap.gpu_temp_c;
            target_req.gpu = false;
            target_req.gpu_load = false;
            target_req.gpu_temp = false;
        } else {
            if hud_req.gpu_load && target_req.gpu_load {
                out.gpu_load_pct = hud_snap.gpu_load_pct;
                target_req.gpu_load = false;
            }
            if hud_req.gpu_temp && target_req.gpu_temp {
                out.gpu_temp_c = hud_snap.gpu_temp_c;
                target_req.gpu_temp = false;
            }
        }
    }
    if hud_req.ram && target_req.ram {
        out.mem_load_pct = hud_snap.mem_load_pct;
        out.mem_used_gb = hud_snap.mem_used_gb;
        out.mem_total_gb = hud_snap.mem_total_gb;
        target_req.ram = false;
    }
}

fn merge_tooltip_delta(
    missing: HudSensorRequest,
    delta: SensorSnapshot,
    snap: &mut SensorSnapshot,
) {
    snap.elevated |= delta.elevated;
    snap.fan1_rpm = delta.fan1_rpm;
    snap.fan2_rpm = delta.fan2_rpm;
    snap.fan1_target_rpm = delta.fan1_target_rpm;
    snap.fan2_target_rpm = delta.fan2_target_rpm;
    if !missing.is_empty() {
        if missing.cpu_load {
            snap.cpu_load_pct = delta.cpu_load_pct;
        }
        if missing.cpu_ec_temp {
            snap.cpu_temp_c = delta.cpu_temp_c;
        }
        if missing.ram {
            snap.mem_load_pct = delta.mem_load_pct;
            snap.mem_used_gb = delta.mem_used_gb;
            snap.mem_total_gb = delta.mem_total_gb;
        }
        if missing.gpu {
            let dgpu_inactive = delta.dgpu_power_state.eq_ignore_ascii_case("sleeping")
                || delta.dgpu_power_state.eq_ignore_ascii_case("not_present")
                || delta.dgpu_power_state.eq_ignore_ascii_case("notpresent");
            snap.dgpu_power_state = delta.dgpu_power_state;
            snap.gpu_mem_temp_c = delta.gpu_mem_temp_c;
            snap.gpu_power_w = delta.gpu_power_w;
            snap.gpu_clock_mhz = delta.gpu_clock_mhz;
            snap.gpu_mem_clock_mhz = delta.gpu_mem_clock_mhz;
            snap.gpu_mem_used_mb = delta.gpu_mem_used_mb;
            snap.gpu_mem_total_mb = delta.gpu_mem_total_mb;
            if dgpu_inactive {
                snap.gpu_load_pct = None;
                snap.gpu_temp_c = None;
            } else {
                if missing.gpu_load {
                    snap.gpu_load_pct = delta.gpu_load_pct;
                }
                if missing.gpu_temp {
                    snap.gpu_temp_c = delta.gpu_temp_c;
                }
            }
        }
    }
}

/// Lightweight tray tooltip snapshot: CPU/GPU/RAM/fans only, skipping battery
/// temperature and charger wattage EC reads that the tooltip never displays.
pub fn read_tray_tooltip() -> SensorSnapshot {
    if let Ok(cache) = DASHBOARD_CACHE.lock() {
        if let Some((snapshot, at)) = cache.as_ref() {
            if at.elapsed() < SENSOR_CACHE_TTL {
                return snapshot.clone();
            }
        }
    }
    if let Ok(cache) = TOOLTIP_CACHE.lock() {
        if let Some((snapshot, at)) = cache.as_ref() {
            if at.elapsed() < SENSOR_CACHE_TTL {
                return snapshot.clone();
            }
        }
    }
    let mut missing = HudSensorRequest {
        cpu_load: true,
        cpu_ec_temp: true,
        gpu: true,
        gpu_load: true,
        gpu_temp: true,
        ram: true,
    };
    let mut snap = SensorSnapshot::default();
    let fresh_hud = HUD_SENSOR_CACHE.lock().ok().and_then(|cache| {
        cache
            .as_ref()
            .filter(|(_, _, at)| at.elapsed() < SENSOR_CACHE_TTL)
            .map(|(req, s, _)| (*req, s.clone()))
    });
    if let Some((hud_req, hud_snap)) = fresh_hud {
        merge_fresh_hud_into_tooltip(hud_req, &hud_snap, &mut missing, &mut snap);
    }
    let delta = sample_subset(missing, true, false);
    merge_tooltip_delta(missing, delta, &mut snap);
    if let Ok(mut cache) = TOOLTIP_CACHE.lock() {
        *cache = Some((snap.clone(), Instant::now()));
    }
    snap
}

/// Game HUD samples only enabled groups. An FPS-only or clock-only HUD must
/// not call EC, GPU/PDH, RAM or even the privilege-query API.
pub(crate) fn read_hud(request: HudSensorRequest) -> SensorSnapshot {
    if request.is_empty() {
        return SensorSnapshot::default();
    }
    if let Ok(cache) = HUD_SENSOR_CACHE.lock() {
        if let Some((cached_request, snapshot, at)) = cache.as_ref() {
            if *cached_request == request && at.elapsed() < SENSOR_CACHE_TTL {
                return snapshot.clone();
            }
        }
    }
    let snap = sample_subset(request, false, false);
    if let Ok(mut cache) = HUD_SENSOR_CACHE.lock() {
        *cache = Some((request, snap.clone(), Instant::now()));
    }
    snap
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_hud_request_needs_no_hardware_and_has_no_metrics() {
        let request = HudSensorRequest::default();
        assert!(request.is_empty());
        let snap = read_hud(request);
        assert!(snap.cpu_temp_c.is_none() && snap.cpu_load_pct.is_none());
        assert!(snap.gpu_temp_c.is_none() && snap.fan1_rpm.is_none());
        assert_eq!(snap.mem_total_gb, 0.0);
        assert!(!snap.elevated);
    }

    #[test]
    fn invalidating_full_cache_discards_inflight_old_epoch() {
        invalidate_full_cache();
        let stale_epoch = FULL_CACHE_EPOCH.load(Ordering::Acquire);
        invalidate_full_cache();
        remember_full(&SensorSnapshot::default(), stale_epoch);
        assert!(SENSOR_CACHE.lock().unwrap().is_none());
        let current_epoch = FULL_CACHE_EPOCH.load(Ordering::Acquire);
        remember_full(&SensorSnapshot::default(), current_epoch);
        assert!(SENSOR_CACHE.lock().unwrap().is_some());
        invalidate_full_cache();
    }

    #[test]
    fn decodes_plausible_fan_rpm_and_filters_garbage() {
        // status=0, actual=2400 (0x0960), target=2600 (0x0A28)
        let reply = [0x00, 0x60, 0x09, 0x28, 0x0A];
        assert_eq!(decode_fan(&reply), (Some(2400), Some(2600)));

        // > 8000 RPM is filtered out as invalid sensor reading
        let bogus = [0x00, 0xFF, 0xFF, 0x00, 0x00];
        assert_eq!(decode_fan(&bogus), (None, Some(0)));

        // 0 RPM (fan stopped) is valid
        let stopped = [0x00, 0x00, 0x00, 0x00, 0x00];
        assert_eq!(decode_fan(&stopped), (Some(0), Some(0)));

        // Short reply
        assert_eq!(decode_fan(&[0x00, 0x10]), (None, None));
    }

    #[test]
    fn decodes_charger_watts_from_word_or_byte() {
        // 100W in little-endian u16
        assert_eq!(decode_charger_watts(&[0x00, 100, 0x00]), Some(100));
        // 240W in little-endian u16
        assert_eq!(decode_charger_watts(&[0x00, 240, 0x00]), Some(240));
        // 300W (0x012C) in little-endian u16
        assert_eq!(decode_charger_watts(&[0x00, 0x2C, 0x01]), Some(300));
        // Word out of range (>400), falls back to byte[1] if 5..=250
        assert_eq!(decode_charger_watts(&[0x00, 65, 0xFF]), Some(65));
        // Below 5W is ignored
        assert_eq!(decode_charger_watts(&[0x00, 0, 0]), None);
        assert_eq!(decode_charger_watts(&[0x00, 4, 0]), None);
        // Empty reply
        assert_eq!(decode_charger_watts(&[]), None);
    }

    #[test]
    fn dgpu_telemetry_clears_when_sleeping_and_uses_nvml_fallback_when_active() {
        let nv = win32::NvidiaGpuTelemetry {
            temp_c: Some(46),
            util_pct: Some(12),
            power_w: Some(18.5),
            clock_mhz: Some(1500),
            ..Default::default()
        };
        assert_eq!(
            resolve_dgpu_telemetry(win32::DgpuPowerState::Sleeping, Some(5.0), &nv),
            (None, None, None, None)
        );
        assert_eq!(
            resolve_dgpu_telemetry(win32::DgpuPowerState::NotPresent, Some(5.0), &nv),
            (None, None, None, None)
        );
        assert_eq!(
            resolve_dgpu_telemetry(win32::DgpuPowerState::Active, None, &nv),
            (Some(12), Some(46), Some(18.5), Some(1500))
        );
        assert_eq!(
            resolve_dgpu_telemetry(win32::DgpuPowerState::Active, Some(34.6), &nv),
            (Some(35), Some(46), Some(18.5), Some(1500))
        );
    }

    #[test]
    fn merging_fresh_hud_cache_covers_full_tooltip_without_duplicate_reads() {
        let full = HudSensorRequest {
            cpu_load: true,
            cpu_ec_temp: true,
            gpu: true,
            gpu_load: true,
            gpu_temp: true,
            ram: true,
        };
        let hud_snap = SensorSnapshot {
            elevated: true,
            cpu_load_pct: Some(41),
            cpu_temp_c: Some(72),
            gpu_load_pct: Some(88),
            gpu_temp_c: Some(69),
            gpu_power_w: Some(95.0),
            gpu_clock_mhz: Some(2100),
            dgpu_power_state: "Active".into(),
            mem_load_pct: Some(54),
            mem_used_gb: 17.3,
            mem_total_gb: 32.0,
            ..Default::default()
        };
        let mut missing = full;
        let mut out = SensorSnapshot::default();
        merge_fresh_hud_into_tooltip(full, &hud_snap, &mut missing, &mut out);
        assert!(missing.is_empty());
        assert!(out.elevated);
        assert_eq!(out.cpu_load_pct, Some(41));
        assert_eq!(out.cpu_temp_c, Some(72));
        assert_eq!(out.gpu_load_pct, Some(88));
        assert_eq!(out.gpu_temp_c, Some(69));
        assert_eq!(out.gpu_power_w, Some(95.0));
        assert_eq!(out.gpu_clock_mhz, Some(2100));
        assert_eq!(out.dgpu_power_state, "Active");
        assert_eq!(out.mem_load_pct, Some(54));
        assert_eq!(out.mem_used_gb, 17.3);
        assert_eq!(out.mem_total_gb, 32.0);

        let partial = HudSensorRequest {
            cpu_load: true,
            gpu: true,
            gpu_load: true,
            ram: true,
            ..Default::default()
        };
        let mut missing = full;
        let mut out = SensorSnapshot::default();
        merge_fresh_hud_into_tooltip(partial, &hud_snap, &mut missing, &mut out);
        assert!(!missing.cpu_load);
        assert!(missing.cpu_ec_temp);
        assert!(missing.gpu);
        assert!(!missing.gpu_load);
        assert!(missing.gpu_temp);
        assert!(!missing.ram);
        assert_eq!(out.cpu_load_pct, Some(41));
        assert_eq!(out.gpu_load_pct, Some(88));
        assert_eq!(out.mem_load_pct, Some(54));
    }

    #[test]
    fn sleeping_tooltip_delta_clears_cached_partial_hud_gpu_metrics() {
        let full = HudSensorRequest {
            cpu_load: true,
            cpu_ec_temp: true,
            gpu: true,
            gpu_load: true,
            gpu_temp: true,
            ram: true,
        };
        let hud_snap = SensorSnapshot {
            gpu_load_pct: Some(77),
            gpu_temp_c: Some(68),
            dgpu_power_state: "active".into(),
            ..Default::default()
        };
        let partial = HudSensorRequest {
            gpu: true,
            gpu_load: true,
            ..Default::default()
        };
        let mut missing = full;
        let mut snap = SensorSnapshot::default();
        merge_fresh_hud_into_tooltip(partial, &hud_snap, &mut missing, &mut snap);
        assert!(missing.gpu && !missing.gpu_load && missing.gpu_temp);
        assert_eq!(snap.gpu_load_pct, Some(77));

        let sleeping_delta = SensorSnapshot {
            dgpu_power_state: win32::DgpuPowerState::Sleeping.as_str().into(),
            gpu_temp_c: Some(65),
            ..Default::default()
        };
        merge_tooltip_delta(missing, sleeping_delta, &mut snap);
        assert_eq!(snap.dgpu_power_state, "sleeping");
        assert_eq!(snap.gpu_load_pct, None);
        assert_eq!(snap.gpu_temp_c, None);
    }
}
