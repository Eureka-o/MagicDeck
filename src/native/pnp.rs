//! Native SetupAPI / CfgMgr32 device enable/disable helpers (avoids spawning `powershell.exe`).
use windows::core::GUID;
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Disable_DevNode, CM_Enable_DevNode, CM_Get_DevNode_Status, SetupDiDestroyDeviceInfoList,
    SetupDiEnumDeviceInfo, SetupDiGetClassDevsW, SetupDiGetDeviceRegistryPropertyW,
    CM_DEVNODE_STATUS_FLAGS, CM_DISABLE_UI_NOT_OK, CM_PROB, CR_SUCCESS, DIGCF_PRESENT, DN_STARTED,
    SPDRP_DEVICEDESC, SPDRP_FRIENDLYNAME, SPDRP_HARDWAREID, SP_DEVINFO_DATA,
};
use windows::Win32::Foundation::INVALID_HANDLE_VALUE;

/// `{745a17a0-74d3-11d0-b6fe-00a0c90f57da}`
pub const GUID_DEVCLASS_HIDCLASS: GUID = GUID::from_u128(0x745a17a0_74d3_11d0_b6fe_00a0c90f57da);
/// `{4d36e968-e325-11ce-bfc1-08002be10318}`
pub const GUID_DEVCLASS_DISPLAY: GUID = GUID::from_u128(0x4d36e968_e325_11ce_bfc1_08002be10318);

struct DevInfoSet(windows::Win32::Devices::DeviceAndDriverInstallation::HDEVINFO);
impl Drop for DevInfoSet {
    fn drop(&mut self) {
        unsafe {
            let _ = SetupDiDestroyDeviceInfoList(self.0);
        }
    }
}

fn read_property_utf16(
    dev_info: windows::Win32::Devices::DeviceAndDriverInstallation::HDEVINFO,
    data: &SP_DEVINFO_DATA,
    prop: windows::Win32::Devices::DeviceAndDriverInstallation::SETUP_DI_REGISTRY_PROPERTY,
) -> Option<Vec<String>> {
    let mut needed = 0u32;
    let _ = unsafe { SetupDiGetDeviceRegistryPropertyW(dev_info, data, prop, None, None, Some(&mut needed)) };
    if needed < 2 {
        return None;
    }
    let mut buf = vec![0u8; needed as usize];
    unsafe {
        SetupDiGetDeviceRegistryPropertyW(
            dev_info,
            data,
            prop,
            None,
            Some(&mut buf),
            Some(&mut needed),
        )
        .ok()?;
    }
    let units: Vec<u16> = buf[..(needed as usize).min(buf.len())]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let list: Vec<String> = units
        .split(|&u| u == 0)
        .filter(|s| !s.is_empty())
        .map(String::from_utf16_lossy)
        .collect();
    if list.is_empty() {
        None
    } else {
        Some(list)
    }
}

/// Enables or disables all present devices in `class_guid` whose `SPDRP_HARDWAREID` multi-sz contains
/// `hardware_id` (case-insensitive). Returns the number of matching devices found.
pub fn set_class_devices_by_hardware_id(
    class_guid: &GUID,
    hardware_id: &str,
    enable: bool,
) -> Result<usize, String> {
    let raw = unsafe { SetupDiGetClassDevsW(Some(class_guid), None, None, DIGCF_PRESENT) }
        .map_err(|e| format!("SetupDiGetClassDevsW failed: {e}"))?;
    if raw.0 == INVALID_HANDLE_VALUE.0 as isize {
        return Err("SetupDiGetClassDevsW returned INVALID_HANDLE_VALUE".into());
    }
    let set = DevInfoSet(raw);
    let mut matched = 0usize;
    let mut first_err: Option<String> = None;
    let mut index = 0u32;
    loop {
        let mut data = SP_DEVINFO_DATA {
            cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        };
        if unsafe { SetupDiEnumDeviceInfo(set.0, index, &mut data) }.is_err() {
            break;
        }
        index += 1;
        let Some(ids) = read_property_utf16(set.0, &data, SPDRP_HARDWAREID) else {
            continue;
        };
        if !ids.iter().any(|id| id.eq_ignore_ascii_case(hardware_id)) {
            continue;
        }
        matched += 1;
        let cr = unsafe {
            if enable {
                CM_Enable_DevNode(data.DevInst, 0)
            } else {
                CM_Disable_DevNode(data.DevInst, CM_DISABLE_UI_NOT_OK)
            }
        };
        if cr != CR_SUCCESS && first_err.is_none() {
            first_err = Some(format!("CM_{}_DevNode failed (CONFIGRET={:?})", if enable { "Enable" } else { "Disable" }, cr));
        }
    }
    if let Some(err) = first_err {
        Err(err)
    } else {
        Ok(matched)
    }
}

fn matches_device_names(
    friendly: Option<&[String]>,
    desc: Option<&[String]>,
    targets: &[&str],
) -> bool {
    friendly
        .into_iter()
        .chain(desc)
        .flatten()
        .any(|n| targets.iter().any(|t| n.eq_ignore_ascii_case(t)))
}

/// Enables or disables present devices in `class_guid` whose `SPDRP_FRIENDLYNAME` or
/// `SPDRP_DEVICEDESC` matches any entry in `friendly_names` (case-insensitive) when current
/// started state differs from `enable`.
pub fn set_class_devices_by_friendly_name(
    class_guid: &GUID,
    friendly_names: &[&str],
    enable: bool,
) -> usize {
    let Ok(raw) = (unsafe { SetupDiGetClassDevsW(Some(class_guid), None, None, DIGCF_PRESENT) })
    else {
        return 0;
    };
    if raw.0 == INVALID_HANDLE_VALUE.0 as isize {
        return 0;
    }
    let set = DevInfoSet(raw);
    let mut changed = 0usize;
    let mut index = 0u32;
    loop {
        let mut data = SP_DEVINFO_DATA {
            cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        };
        if unsafe { SetupDiEnumDeviceInfo(set.0, index, &mut data) }.is_err() {
            break;
        }
        index += 1;
        let friendly = read_property_utf16(set.0, &data, SPDRP_FRIENDLYNAME);
        let desc = read_property_utf16(set.0, &data, SPDRP_DEVICEDESC);
        if !matches_device_names(friendly.as_deref(), desc.as_deref(), friendly_names) {
            continue;
        }
        let mut status = CM_DEVNODE_STATUS_FLAGS(0);
        let mut problem = CM_PROB(0);
        let ok_status = unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, data.DevInst, 0) }
            == CR_SUCCESS;
        let is_started = ok_status && (status.0 & DN_STARTED.0) != 0;
        if (enable && !is_started) || (!enable && is_started) {
            let cr = unsafe {
                if enable {
                    CM_Enable_DevNode(data.DevInst, 0)
                } else {
                    CM_Disable_DevNode(data.DevInst, CM_DISABLE_UI_NOT_OK)
                }
            };
            if cr == CR_SUCCESS {
                changed += 1;
            }
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_friendly_or_device_desc_case_insensitively() {
        let targets = ["Virtual Display Adapter", "USB Audio Device"];

        let vdisp_desc = vec!["virtual display adapter".to_string()];
        let audio_desc = vec!["USB Audio Device".to_string()];
        let other_desc = vec!["Integrated Display Adapter".to_string()];
        let vdisp_friendly = vec!["Virtual Display Adapter".to_string()];

        assert!(matches_device_names(None, Some(&vdisp_desc), &targets));
        assert!(matches_device_names(None, Some(&audio_desc), &targets));
        assert!(matches_device_names(Some(&vdisp_friendly), None, &targets));
        assert!(matches_device_names(
            Some(&other_desc),
            Some(&audio_desc),
            &targets
        ));
        assert!(!matches_device_names(None, Some(&other_desc), &targets));
        assert!(!matches_device_names(None, None, &targets));
    }
}
