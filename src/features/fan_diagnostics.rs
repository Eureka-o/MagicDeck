use crate::features::{charge_limit, power_tuning};
use crate::hardware::sensors;
use crate::native::win32;
use serde::Serialize;
use std::ptr::null_mut;
use windows::core::GUID;
use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::System::Power::{
    PowerGetActiveScheme, PowerReadACValueIndex, PowerReadDCValueIndex, PowerSetActiveScheme,
    PowerWriteACValueIndex, PowerWriteDCValueIndex,
};

const SUB_PROCESSOR: GUID = GUID::from_u128(0x54533251_82be_4824_96c1_47b60b740d00);
const PROCTHROTTLEMIN: GUID = GUID::from_u128(0x893dee8e_2bef_41e0_89c6_b55d0929964c);

const SUB_PCIEXPRESS: GUID = GUID::from_u128(0x501a4d13_42af_4429_9fd1_a8218c268e20);
const ASPM: GUID = GUID::from_u128(0xee12f906_d277_404b_b6da_e5fa1a576df5);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticFinding {
    /// "ok" | "warning"
    pub severity: String,
    pub title: String,
    pub detail: String,
    /// Optional 1-click fix identifier: "fix-throttle-min" | "fix-pcie-aspm" | "fix-turbo-efficient"
    pub fix_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FanDiagnosticsReport {
    pub has_warnings: bool,
    pub summary: String,
    pub findings: Vec<DiagnosticFinding>,
}

fn read_power_idx(sub: &GUID, setting: &GUID, dc: bool) -> Option<u32> {
    unsafe {
        let mut scheme: *mut GUID = null_mut();
        if PowerGetActiveScheme(None, &mut scheme).is_err() || scheme.is_null() {
            return None;
        }
        let mut val = 0u32;
        let ok = if dc {
            PowerReadDCValueIndex(None, Some(scheme), Some(sub), Some(setting), &mut val) == 0
        } else {
            PowerReadACValueIndex(None, Some(scheme), Some(sub), Some(setting), &mut val).0 == 0
        };
        let _ = LocalFree(HLOCAL(scheme as *mut _));
        if ok {
            Some(val)
        } else {
            None
        }
    }
}

fn write_power_idx(sub: &GUID, setting: &GUID, ac: bool, dc: bool, val: u32) -> Result<(), String> {
    unsafe {
        let mut scheme: *mut GUID = null_mut();
        if PowerGetActiveScheme(None, &mut scheme).is_err() || scheme.is_null() {
            return Err("Could not read active power scheme".into());
        }
        if ac {
            let _ = PowerWriteACValueIndex(None, scheme, Some(sub), Some(setting), val);
        }
        if dc {
            let _ = PowerWriteDCValueIndex(None, scheme, Some(sub), Some(setting), val);
        }
        let _ = PowerSetActiveScheme(None, Some(scheme));
        let _ = LocalFree(HLOCAL(scheme as *mut _));
        Ok(())
    }
}

pub fn apply_fix(fix_id: &str) -> Result<(), String> {
    let plugged = win32::get_power_state().plugged_in;
    match fix_id {
        "fix-throttle-min" => write_power_idx(&SUB_PROCESSOR, &PROCTHROTTLEMIN, plugged, !plugged, 5),
        "fix-pcie-aspm" => write_power_idx(&SUB_PCIEXPRESS, &ASPM, false, true, 2),
        "fix-turbo-efficient" => power_tuning::set_turbo_mode("efficient"),
        _ => Err(format!("Unknown diagnostic fix: {fix_id}")),
    }
}

pub fn evaluate_findings(
    plugged_in: bool,
    dgpu_state: win32::DgpuPowerState,
    cpu_load: Option<u8>,
    cpu_temp: Option<u8>,
    proc_min_ac: Option<u32>,
    proc_min_dc: Option<u32>,
    aspm_dc: Option<u32>,
    turbo_mode: &str,
    charge_turbo: bool,
) -> FanDiagnosticsReport {
    let mut findings = Vec::new();

    // 1. dGPU D0/D3cold check
    if dgpu_state == win32::DgpuPowerState::Active && !plugged_in {
        findings.push(DiagnosticFinding {
            severity: "warning".into(),
            title: "Discrete GPU is awake on battery".into(),
            detail: "An app or background overlay is keeping the NVIDIA GPU awake, increasing heat and fan noise.".into(),
            fix_id: None,
        });
    } else if dgpu_state == win32::DgpuPowerState::Sleeping {
        findings.push(DiagnosticFinding {
            severity: "ok".into(),
            title: "Discrete GPU is sleeping".into(),
            detail: "The NVIDIA GPU is properly powered down and draws zero idle watts.".into(),
            fix_id: None,
        });
    }

    // 2. Minimum processor state (PROCTHROTTLEMIN)
    let min_val = if plugged_in { proc_min_ac } else { proc_min_dc }.unwrap_or(5);
    if min_val > 10 {
        findings.push(DiagnosticFinding {
            severity: "warning".into(),
            title: format!("High minimum CPU state ({min_val}%)"),
            detail: "PROCTHROTTLEMIN prevents the CPU from downclocking at idle. Lowering it to 5% reduces idle temps and fan spin.".into(),
            fix_id: Some("fix-throttle-min".into()),
        });
    }

    // 3. PCIe Link State Power Management (ASPM) on battery
    if aspm_dc == Some(0) {
        findings.push(DiagnosticFinding {
            severity: "warning".into(),
            title: "PCIe ASPM is disabled on battery".into(),
            detail: "Disabling PCIe Link State Power Management increases idle wattage and heat.".into(),
            fix_id: Some("fix-pcie-aspm".into()),
        });
    }

    // 4. CPU load & temperature
    if let Some(load) = cpu_load {
        if load >= 35 {
            findings.push(DiagnosticFinding {
                severity: "warning".into(),
                title: format!("Elevated background CPU load ({load}%)"),
                detail: "A background process is actively using the CPU. Check Task Manager for indexers, updates, or browser tabs.".into(),
                fix_id: None,
            });
        }
    }
    if let Some(temp) = cpu_temp {
        if temp >= 68 && cpu_load.unwrap_or(0) < 25 {
            findings.push(DiagnosticFinding {
                severity: "warning".into(),
                title: format!("High idle CPU temperature ({temp}°C)"),
                detail: "CPU is warm despite low load. Consider switching CPU Turbo Boost to Efficient or running Fan Dust Cleaning.".into(),
                fix_id: if turbo_mode == "full" {
                    Some("fix-turbo-efficient".into())
                } else {
                    None
                },
            });
        }
    }

    // 5. Charge Turbo heat note
    if charge_turbo && plugged_in {
        findings.push(DiagnosticFinding {
            severity: "warning".into(),
            title: "Charge Turbo is active".into(),
            detail: "Fast charging generates extra battery and VRM heat, which can trigger fans even at low CPU load.".into(),
            fix_id: None,
        });
    }

    let warn_count = findings.iter().filter(|f| f.severity == "warning").count();
    if findings.is_empty() {
        findings.push(DiagnosticFinding {
            severity: "ok".into(),
            title: "No abnormal noise sources detected".into(),
            detail: "Power plan, PCIe ASPM, CPU load, and GPU sleep state look healthy.".into(),
            fix_id: None,
        });
    }

    let summary = if warn_count == 0 {
        "System cooling and power settings look healthy.".into()
    } else {
        format!("Found {warn_count} potential cause(s) of elevated heat or fan noise.")
    };

    FanDiagnosticsReport {
        has_warnings: warn_count > 0,
        summary,
        findings,
    }
}

pub fn run_diagnostics() -> FanDiagnosticsReport {
    let plugged_in = win32::get_power_state().plugged_in;
    let dgpu_state = win32::read_dgpu_power_state();
    let snap = sensors::read_all();
    let proc_min_ac = read_power_idx(&SUB_PROCESSOR, &PROCTHROTTLEMIN, false);
    let proc_min_dc = read_power_idx(&SUB_PROCESSOR, &PROCTHROTTLEMIN, true);
    let aspm_dc = read_power_idx(&SUB_PCIEXPRESS, &ASPM, true);
    let turbo = power_tuning::read_turbo_mode();
    let (_, charge_turbo) = charge_limit::read_charge_turbo();

    evaluate_findings(
        plugged_in,
        dgpu_state,
        snap.cpu_load_pct,
        snap.cpu_temp_c,
        proc_min_ac,
        proc_min_dc,
        aspm_dc,
        &turbo,
        charge_turbo,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_high_throttle_min_disabled_aspm_and_awake_dgpu_on_battery() {
        let rep = evaluate_findings(
            false,
            win32::DgpuPowerState::Active,
            Some(12),
            Some(72),
            Some(5),
            Some(100),
            Some(0),
            "full",
            false,
        );
        assert!(rep.has_warnings);
        let fixes: Vec<&str> = rep
            .findings
            .iter()
            .filter_map(|f| f.fix_id.as_deref())
            .collect();
        assert!(fixes.contains(&"fix-throttle-min"));
        assert!(fixes.contains(&"fix-pcie-aspm"));
        assert!(fixes.contains(&"fix-turbo-efficient"));
    }

    #[test]
    fn reports_healthy_when_all_metrics_are_clean() {
        let rep = evaluate_findings(
            false,
            win32::DgpuPowerState::Sleeping,
            Some(5),
            Some(42),
            Some(5),
            Some(5),
            Some(2),
            "efficient",
            false,
        );
        assert!(!rep.has_warnings);
    }
}
