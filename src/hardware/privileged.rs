use crate::features::{charge_limit, devices, drivers, fn_lock, keyboard_light, performance_mode};
use crate::native::registry::{self, H_SUPER_KEY};
use crate::native::win32;

/// Exit code returned by `--set-*` helpers when an action succeeded and requires a reboot.
pub const EXIT_CODE_OK_REBOOT_NEEDED: u32 = 200;
/// The elevated process cannot prove whether the device applied its command.
pub const EXIT_CODE_UNCONFIRMED: u32 = 201;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivilegedOutcome {
    Applied,
    AppliedNeedsReboot,
    Unconfirmed,
}

impl PrivilegedOutcome {
    pub(crate) fn confirmed(self) -> Result<(), String> {
        match self {
            Self::Applied | Self::AppliedNeedsReboot => Ok(()),
            Self::Unconfirmed => Err("操作结果未确认，请刷新确认当前状态".into()),
        }
    }
}

/// Runs a privileged hardware action in-process when elevated, or spawns an elevated copy
/// (`--set-<name> <value>`) through UAC when running in limited mode, preserving structured outcomes.
pub fn run_action_detailed(
    name: &str,
    value: &str,
    allow_uac: bool,
) -> Result<PrivilegedOutcome, String> {
    // Recursive for a caller already holding the transaction on this thread.
    // The helper enters run_local_detailed directly, never this parent lock.
    let _charge = (name == "charge-limit")
        .then(charge_limit::charge_transaction)
        .transpose()?;
    if win32::is_elevated() {
        // run_local_detailed already persists the true resulting hardware state (e.g. fallback to
        // Dim if BIOS refuses Auto keyboard light). Do not overwrite it with the raw requested value.
        return run_local_detailed(name, value);
    }
    if !allow_uac {
        return Err("Administrator rights are required".into());
    }
    let flag = format!("--set-{name}");
    let cmdline = win32::join_win_args(&[flag.as_str(), value]);
    let result = win32::run_elevated_self_checked(&cmdline)?;
    let outcome = helper_outcome(name, result)?;
    if outcome != PrivilegedOutcome::Unconfirmed {
        // Persist in the interactive user's HKCU even when UAC used another account.
        persist_user_state(name, value);
    }
    Ok(outcome)
}

fn helper_outcome(
    name: &str,
    result: win32::ElevatedRunOutcome,
) -> Result<PrivilegedOutcome, String> {
    match result {
        win32::ElevatedRunOutcome::Exited(0) => Ok(PrivilegedOutcome::Applied),
        win32::ElevatedRunOutcome::Exited(code) if code == EXIT_CODE_OK_REBOOT_NEEDED => {
            Ok(PrivilegedOutcome::AppliedNeedsReboot)
        }
        win32::ElevatedRunOutcome::UnconfirmedNoHandle
        | win32::ElevatedRunOutcome::Exited(EXIT_CODE_UNCONFIRMED) => Ok(PrivilegedOutcome::Unconfirmed),
        win32::ElevatedRunOutcome::Exited(_) if name == "charge-limit" => {
            // A failed or interrupted helper may have executed the first Off command.
            Ok(PrivilegedOutcome::Unconfirmed)
        }
        win32::ElevatedRunOutcome::Exited(exit_code) => {
            Err(format!("Elevated helper exited with code {exit_code}"))
        }
    }
}

/// Runs a privileged hardware action in-process when elevated, or spawns an elevated copy
/// (`--set-<name> <value>`) through UAC when running in limited mode.
pub fn run_action(name: &str, value: &str, allow_uac: bool) -> Result<(), String> {
    match run_action_detailed(name, value, allow_uac)? {
        PrivilegedOutcome::Unconfirmed if name != "charge-limit" => {
            Err(crate::native::wmi::result_unknown("提权操作结果未确认，请刷新确认当前状态"))
        }
        outcome => outcome.confirmed(),
    }
}

fn persist_user_state(name: &str, value: &str) {
    match name {
        "charge-limit" => {
            if let Some((s, e)) = charge_limit::parse_custom_preset(value) {
                let label = format!("Custom:{s}-{e}");
                let _ = registry::write_hkcu_string(H_SUPER_KEY, "Charge.Current", Some(&label));
            } else if let Ok((s, e)) = charge_limit::range(value) {
                if let Some(canonical) = charge_limit::from_range(s, e) {
                    let _ = registry::write_hkcu_string(
                        H_SUPER_KEY,
                        "Charge.Current",
                        Some(canonical),
                    );
                }
            }
        }
        "keyboard-light" => {
            if let Ok(code) = keyboard_light::mode_byte(value) {
                if let Some(canonical) = keyboard_light::from_mode_byte(code) {
                    let _ = registry::write_hkcu_string(
                        H_SUPER_KEY,
                        "Light.Current",
                        Some(canonical),
                    );
                    let _ = registry::write_hkcu_string(
                        H_SUPER_KEY,
                        "Light.Chosen",
                        Some(canonical),
                    );
                    keyboard_light::note_manual_override();
                }
            }
        }
        "keyboard-light-timeout" => {
            if let Ok(secs) = value.parse::<u32>() {
                let _ = registry::write_hkcu_dword(
                    H_SUPER_KEY,
                    "Light.IdleSeconds",
                    Some(secs),
                );
            }
        }
        "fn-mode" => {
            if let Ok(canonical) = fn_lock::canonical_mode(value) {
                let _ = registry::write_hkcu_string(
                    H_SUPER_KEY,
                    "Keys.FnMode",
                    Some(canonical),
                );
            }
        }
        "performance-mode" => {
            if let Ok(code) = performance_mode::encode_state(value) {
                if let Some(canonical) = performance_mode::decode_state(code) {
                    performance_mode::store_state(canonical, true);
                }
            }
        }
        "hunter-gear" => {
            if let Ok(g) = value.trim().parse::<u32>() {
                if (1..=5).contains(&g) {
                    performance_mode::store_state("Hunter", true);
                    let _ = registry::write_hkcu_dword(H_SUPER_KEY, "Performance.HunterGear", Some(g));
                }
            }
        }
        "touchscreen-off" => {
            if let Ok(off) = parse_bool(value) {
                let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Touchscreen.Off", Some(off));
            }
        }
        "camera-off" => {
            if let Ok(off) = parse_bool(value) {
                let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Camera.Off", Some(off));
            }
        }
        "gpu-mode" => {
            let _ = registry::write_hkcu_string(H_SUPER_KEY, "Gpu.Mode", Some(value));
        }
        "charge-turbo" => {
            if let Ok(en) = parse_bool(value) {
                let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Charge.Turbo", Some(en));
            }
        }
        "lid-power-on" => {
            if let Ok(en) = parse_bool(value) {
                let _ = registry::write_hkcu_flag(H_SUPER_KEY, "LidPowerOn.Enabled", Some(en));
            }
        }
        "power-unlock" => {
            if let Ok(en) = parse_bool(value) {
                let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Power.Unlock", Some(en));
            }
        }
        "gpu-oc" => {
            if let Some((c_s, m_s)) = value.split_once(',') {
                if let (Ok(core), Ok(mem)) = (c_s.parse::<i32>(), m_s.parse::<i32>()) {
                    let c = core.clamp(
                        crate::features::gpu_oc::CORE_MIN_MHZ,
                        crate::features::gpu_oc::CORE_MAX_MHZ,
                    );
                    let m = mem.clamp(
                        crate::features::gpu_oc::MEM_MIN_MHZ,
                        crate::features::gpu_oc::MEM_MAX_MHZ,
                    );
                    let _ = registry::write_hkcu_dword(H_SUPER_KEY, "GpuOc.CoreMhz", Some(c as u32));
                    let _ = registry::write_hkcu_dword(H_SUPER_KEY, "GpuOc.MemMhz", Some(m as u32));
                }
            }
        }
        "gpu-power" => {
            let parts: Vec<&str> = value.split(',').collect();
            if parts.len() == 3 {
                if let (Ok(tgp), Ok(temp), Ok(cpu)) = (
                    parts[0].parse::<u32>(),
                    parts[1].parse::<u32>(),
                    parts[2].parse::<u32>(),
                ) {
                    let _ = registry::write_hkcu_dword(
                        H_SUPER_KEY,
                        "GpuOc.MaxTgpW",
                        Some(tgp.clamp(
                            crate::features::gpu_oc::TGP_MIN_W,
                            crate::features::gpu_oc::TGP_MAX_W,
                        )),
                    );
                    let _ = registry::write_hkcu_dword(
                        H_SUPER_KEY,
                        "GpuOc.MaxTempC",
                        Some(temp.clamp(
                            crate::features::gpu_oc::TEMP_MIN_C,
                            crate::features::gpu_oc::TEMP_MAX_C,
                        )),
                    );
                    let _ = registry::write_hkcu_dword(
                        H_SUPER_KEY,
                        "GpuOc.CpuWattW",
                        Some(cpu.clamp(
                            crate::features::gpu_oc::CPU_MIN_W,
                            crate::features::gpu_oc::CPU_MAX_W,
                        )),
                    );
                }
            }
        }
        "nv-fps-limit" => {
            if let Ok(fps) = value.parse::<u32>() {
                let _ = registry::write_hkcu_dword(
                    H_SUPER_KEY,
                    "GpuOc.FpsLimit",
                    Some(crate::features::gpu_oc::clamp_fps_limit(fps)),
                );
            }
        }
        "nv-power-mode" => {
            let (canonical, _) = crate::features::gpu_oc::canonical_nv_power_mode(value);
            let _ = registry::write_hkcu_string(H_SUPER_KEY, "GpuOc.NvPowerMode", Some(canonical));
        }
        "startup-enabled" => {
            crate::maintenance::autostart::invalidate_cache();
        }
        _ => {}
    }
}

pub fn run_local(name: &str, value: &str) -> Result<(), String> {
    run_local_detailed(name, value)?.confirmed()
}

pub fn run_local_detailed(name: &str, value: &str) -> Result<PrivilegedOutcome, String> {
    if name == "charge-limit" {
        return charge_limit::apply_preset_detailed(value);
    }
    if name == "gpu-mode" {
        let needs_reboot = crate::features::gpu_mux::apply_mode(value)?;
        return Ok(if needs_reboot {
            PrivilegedOutcome::AppliedNeedsReboot
        } else {
            PrivilegedOutcome::Applied
        });
    }
    run_local_inner(name, value)?;
    Ok(PrivilegedOutcome::Applied)
}

fn run_local_inner(name: &str, value: &str) -> Result<(), String> {
    match name {
        "charge-turbo" => charge_limit::set_charge_turbo(parse_bool(value)?),
        "lid-power-on" => devices::set_lid_power_on(parse_bool(value)?),
        "power-unlock" => devices::set_power_unlock(parse_bool(value)?),
        "reboot-uefi" => win32::reboot_to_uefi(),
        "cpu-turbo" => {
            let res = crate::features::power_tuning::set_turbo_mode(value);
            crate::features::power_tuning::invalidate_state_cache();
            res
        }
        "sleep-hibernate" => {
            let secs: u32 = value.parse().map_err(|_| format!("Invalid seconds: {value}"))?;
            let res = crate::features::power_tuning::set_sleep_hibernate_dc_secs(secs);
            crate::features::power_tuning::invalidate_state_cache();
            res
        }
        "battery-saver" => {
            let pct: u32 = value.parse().map_err(|_| format!("Invalid percent: {value}"))?;
            let res = crate::features::power_tuning::set_battery_saver_threshold(pct);
            crate::features::power_tuning::invalidate_state_cache();
            res
        }
        "keyboard-light" => keyboard_light::apply_mode(value),
        "keyboard-light-timeout" => {
            let secs: u16 = value.parse().map_err(|_| format!("Invalid timeout: {value}"))?;
            keyboard_light::apply_idle_timeout(secs)
        }
        "fn-mode" => fn_lock::set_mode(value),
        "performance-mode" => performance_mode::set_state(value),
        "performance-mode-ephemeral" => performance_mode::set_state_ephemeral(value),
        "hunter-gear" => {
            let gear: u8 = value.trim().parse().map_err(|_| format!("Invalid Hunter gear: {value}"))?;
            performance_mode::set_hunter_gear(gear).map(|_| ())
        }
        "hunter-gear-ephemeral" => {
            let gear: u8 = value.trim().parse().map_err(|_| format!("Invalid Hunter gear: {value}"))?;
            performance_mode::set_hunter_gear_ephemeral(gear).map(|_| ())
        }
        "camera-off" => devices::set_camera_off(parse_bool(value)?),
        "spatial-audio" => devices::set_spatial_audio(parse_bool(value)?),
        "touchscreen-off" => devices::set_touchscreen_disabled(parse_bool(value)?),
        "startup-enabled" => crate::maintenance::autostart::set_enabled(parse_bool(value)?),
        "gpu-bios-mode" => devices::set_gpu_bios_mode(value),
        "gpu-mode" => crate::features::gpu_mux::apply_mode(value).map(|_| ()),
        "fan-full" => crate::features::cooling::set_fan_full(parse_bool(value)?),
        "fan-custom" => crate::features::cooling::set_custom_curve_enabled(parse_bool(value)?),
        "fan-clean" => crate::features::cooling::set_fan_clean(parse_bool(value)?),
        "fan-preset" => crate::features::cooling::apply_curve_preset(value),
        "fan-point" => {
            let (i_s, v_s) = value
                .split_once(':')
                .ok_or_else(|| format!("Invalid fan-point format: {value}"))?;
            let idx: usize = i_s.parse().map_err(|_| format!("Invalid fan index: {i_s}"))?;
            let val: u8 = v_s.parse().map_err(|_| format!("Invalid fan percent: {v_s}"))?;
            crate::features::cooling::set_curve_point(idx, val)
        }
        "gpu-oc" => {
            let (c_s, m_s) = value
                .split_once(',')
                .ok_or_else(|| format!("Invalid gpu-oc format: {value}"))?;
            let core: i32 = c_s.parse().map_err(|_| format!("Invalid core MHz: {c_s}"))?;
            let mem: i32 = m_s.parse().map_err(|_| format!("Invalid mem MHz: {m_s}"))?;
            crate::features::gpu_oc::apply_clocks(core, mem)
        }
        "gpu-oc-ephemeral" => {
            let (c_s, m_s) = value
                .split_once(',')
                .ok_or_else(|| format!("Invalid gpu-oc-ephemeral format: {value}"))?;
            let core: i32 = c_s.parse().map_err(|_| format!("Invalid core MHz: {c_s}"))?;
            let mem: i32 = m_s.parse().map_err(|_| format!("Invalid mem MHz: {m_s}"))?;
            crate::features::gpu_oc::apply_clocks_ephemeral(core, mem)
        }
        "gpu-power" => {
            let parts: Vec<&str> = value.split(',').collect();
            if parts.len() != 3 {
                return Err(format!("Invalid gpu-power format: {value}"));
            }
            let tgp: u32 = parts[0].parse().map_err(|_| format!("Invalid TGP: {}", parts[0]))?;
            let temp: u32 = parts[1].parse().map_err(|_| format!("Invalid Temp: {}", parts[1]))?;
            let cpu: u32 = parts[2].parse().map_err(|_| format!("Invalid CPU W: {}", parts[2]))?;
            crate::features::gpu_oc::apply_power_limits(tgp, temp, cpu)
        }
        "nv-fps-limit" => {
            let fps: u32 = value.parse().map_err(|_| format!("Invalid FPS limit: {value}"))?;
            crate::features::gpu_oc::set_fps_limit(fps)
        }
        "nv-power-mode" => crate::features::gpu_oc::set_nv_power_mode(value),
        "vbs-enabled" => devices::set_vbs_enabled(parse_bool(value)?),
        "touchpad-enabled" => devices::set_touchpad_enabled(parse_bool(value)?),
        "wifi-enabled" => devices::set_wifi_enabled(parse_bool(value)?),
        "backup-drivers" => drivers::run_backup_local(value),
        _ => Err(format!("Unknown privileged action: {name}")),
    }
}

fn parse_bool(s: &str) -> Result<bool, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "on" => Ok(true),
        "false" | "0" | "off" => Ok(false),
        _ => Err(format!("Invalid boolean value: {s}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use win32::ElevatedRunOutcome::{Exited, UnconfirmedNoHandle};

    #[test]
    fn charge_helper_cannot_prove_a_failed_write_had_no_effect() {
        for result in [UnconfirmedNoHandle, Exited(1)] {
            let outcome = helper_outcome("charge-limit", result).unwrap();
            assert_eq!(outcome, PrivilegedOutcome::Unconfirmed);
            assert!(outcome.confirmed().is_err());
        }
        assert_eq!(helper_outcome("charge-limit", Exited(0)), Ok(PrivilegedOutcome::Applied));
        assert!(helper_outcome("gpu-mode", Exited(1)).is_err());
        assert_eq!(helper_outcome("fan-curve", Exited(EXIT_CODE_UNCONFIRMED)),
            Ok(PrivilegedOutcome::Unconfirmed));
        assert_eq!(
            helper_outcome("gpu-mode", Exited(EXIT_CODE_OK_REBOOT_NEEDED)),
            Ok(PrivilegedOutcome::AppliedNeedsReboot)
        );
    }
}
