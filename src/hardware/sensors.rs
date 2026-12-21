use crate::features::{charge_limit, keyboard_light, performance_mode};
use crate::hardware::{bios, specs};
use crate::native::win32;
use serde::Serialize;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MAX_PLAUSIBLE_RPM: u16 = 8000;
const CPU_ZONE: u8 = 0x00;
const BATTERY_ZONE: u8 = 0x0E;
const SENSOR_CACHE_TTL: Duration = Duration::from_millis(1200);

static SENSOR_CACHE: Mutex<Option<(SensorSnapshot, Instant)>> = Mutex::new(None);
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
    bios::try_run(bios::command(0x02, 0x02, &[zone]))
        .and_then(|r| bios::byte(&r, 2))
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
    (load_pct, nvml_tel.temp_c, nvml_tel.power_w, nvml_tel.clock_mhz)
}

pub fn read_all() -> SensorSnapshot {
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
    } else {
        crate::hardware::gpu_load::sample_gpu_load_pct()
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
        if let Ok(mut g) = SENSOR_CACHE.lock() {
            *g = Some((snap.clone(), Instant::now()));
        }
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
        gpu_mem_temp_c: if dgpu_inactive { None } else { gpu_tel.mem_temp_c },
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
    if let Ok(mut g) = SENSOR_CACHE.lock() {
        *g = Some((snap.clone(), Instant::now()));
    }
    snap
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
