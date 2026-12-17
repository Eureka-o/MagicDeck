use crate::native::registry::{self, H_SUPER_KEY};
use crate::hardware::bios;
use crate::native::registry::{
    has_hklm_key, read_hklm_dword, write_hklm_dword,
};
use crate::native::win32;

const CAMERA_KEYS: &[&str] = &[
    r"SOFTWARE\HONOR\ASvidDMFT\Settings",
    r"SOFTWARE\Huawei\ASvidDMFT\Settings",
];
const CAMERA_VAL: &str = "CameraStatus";
const AWINIC_KEY: &str = r"SOFTWARE\AwinicAPO\mode";
const AWINIC_VAL: &str = "mode";
const HONOR_APO_KEY: &str = r"SOFTWARE\HonorAPO";
const HONOR_APO_VAL: &str = "HonorAlgoMode";
const HUAWEI_APO_KEY: &str = r"SOFTWARE\HuaweiAPO";
const HUAWEI_APO_VAL: &str = "HuaweiAlgoMode";

pub fn is_camera_off() -> bool {
    CAMERA_KEYS
        .iter()
        .find_map(|k| read_hklm_dword(k, CAMERA_VAL))
        == Some(0)
}

pub fn set_camera_off(off: bool) -> Result<(), String> {
    let val = if off { 0 } else { 1 };
    let mut wrote = false;
    for key in CAMERA_KEYS {
        if has_hklm_key(key) {
            write_hklm_dword(key, CAMERA_VAL, val)?;
            wrote = true;
        }
    }
    if !wrote {
        let default_key = if crate::hardware::vendor::LaptopVendor::detect().is_huawei() {
            CAMERA_KEYS[1]
        } else {
            CAMERA_KEYS[0]
        };
        write_hklm_dword(default_key, CAMERA_VAL, val)?;
    }
    Ok(())
}

pub fn choose_camera_off(off: bool) -> Result<(), String> {
    crate::hardware::privileged::run_action("camera-off", if off { "true" } else { "false" }, true)
}

pub fn is_spatial_audio_supported() -> bool {
    has_hklm_key(AWINIC_KEY) || has_hklm_key(HONOR_APO_KEY) || has_hklm_key(HUAWEI_APO_KEY)
}

pub fn is_spatial_audio() -> Option<bool> {
    read_hklm_dword(AWINIC_KEY, AWINIC_VAL)
        .or_else(|| read_hklm_dword(HONOR_APO_KEY, HONOR_APO_VAL))
        .or_else(|| read_hklm_dword(HUAWEI_APO_KEY, HUAWEI_APO_VAL))
        .map(|v| v == 11)
}

pub fn set_spatial_audio(spatial: bool) -> Result<(), String> {
    let val = if spatial { 11 } else { 1 };
    let mut wrote = false;
    for (key, name) in [
        (AWINIC_KEY, AWINIC_VAL),
        (HONOR_APO_KEY, HONOR_APO_VAL),
        (HUAWEI_APO_KEY, HUAWEI_APO_VAL),
    ] {
        if has_hklm_key(key) {
            write_hklm_dword(key, name, val)?;
            wrote = true;
        }
    }
    if !wrote {
        let _ = write_hklm_dword(AWINIC_KEY, AWINIC_VAL, val);
        let _ = write_hklm_dword(HONOR_APO_KEY, HONOR_APO_VAL, val);
    }
    Ok(())
}

pub fn choose_spatial_audio(spatial: bool) -> Result<(), String> {
    crate::hardware::privileged::run_action(
        "spatial-audio",
        if spatial { "true" } else { "false" },
        true,
    )?;
    let _ = crate::native::registry::write_hkcu_flag(
        crate::native::registry::H_SUPER_KEY,
        "Sound.Spatial",
        Some(spatial),
    );
    Ok(())
}

pub fn is_mic_muted() -> Option<bool> {
    win32::is_default_mic_muted()
}

pub fn set_mic_muted(muted: bool) -> Result<bool, String> {
    let next = win32::set_default_mic_muted(muted)?;
    let _ = set_mic_led(next);
    Ok(next)
}

pub fn toggle_mic_mute() -> Result<bool, String> {
    let muted = win32::toggle_default_mic_mute()?;
    let _ = set_mic_led(muted);
    Ok(muted)
}

pub fn set_mic_led(muted: bool) -> Result<(), String> {
    bios::run(bios::command(0x04, 0x0B, &[if muted { 1 } else { 0 }])).map_err(|e| e.to_string())?;
    Ok(())
}

pub fn is_touchscreen_supported() -> bool {
    use std::sync::OnceLock;
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_DIGITIZER};
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        // NID_INTEGRATED_TOUCH = 0x01
        let flags = unsafe { GetSystemMetrics(SM_DIGITIZER) };
        (flags & 0x01) != 0
            || registry::read_hkcu_flag(H_SUPER_KEY, "Touchscreen.Off").is_some()
    })
}

pub fn is_touchscreen_disabled() -> Option<bool> {
    registry::read_hkcu_flag(H_SUPER_KEY, "Touchscreen.Off")
}

pub fn set_touchscreen_disabled(disabled: bool) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    // Uses pnputil on known touch collection; full CfgMgr enumeration can match HIDClass touchscreen
    let action = if disabled { "/disable-device" } else { "/enable-device" };
    let out = std::process::Command::new("pnputil.exe")
        .args(["/enum-devices", "/class", "HIDClass", "/connected"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("pnputil failed: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut ids = Vec::new();
    let mut last_id: Option<String> = None;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Instance ID:") {
            last_id = Some(rest.trim().to_string());
        } else if trimmed.to_ascii_lowercase().contains("touch screen") {
            if let Some(id) = last_id.take() {
                ids.push(id);
            }
        } else if let Some(ref id) = last_id {
            if id.to_ascii_uppercase().starts_with(r"HID\FTSC1000&COL01") {
                ids.push(id.clone());
                last_id = None;
            }
        }
    }
    if ids.is_empty() {
        return Err("Touchscreen device not found.".into());
    }
    for id in ids {
        let res = std::process::Command::new("pnputil.exe")
            .args([action, &id])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| format!("pnputil failed: {e}"))?;
        if !res.status.success() {
            return Err(String::from_utf8_lossy(&res.stdout).trim().to_string());
        }
    }
    let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Touchscreen.Off", Some(disabled));
    Ok(())
}

pub use crate::features::gpu_mux::GpuMuxStatus;

pub fn read_gpu_mux_status() -> GpuMuxStatus {
    crate::features::gpu_mux::read_status()
}

pub fn set_gpu_bios_mode(mode: &str) -> Result<(), String> {
    crate::features::gpu_mux::apply_mode(mode).map(|_| ())
}


const PTP_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\PrecisionTouchPad";
const VBS_KEY: &str = r"SYSTEM\CurrentControlSet\Control\DeviceGuard";
const HVCI_KEY: &str =
    r"SYSTEM\CurrentControlSet\Control\DeviceGuard\Scenarios\HypervisorEnforcedCodeIntegrity";

pub fn is_touchpad_enabled() -> bool {
    // Primary: real hardware state from HONOR/HUAWEI BIOS (`02 0F FF`, HNSDK_GetTouchpadState)
    if win32::is_elevated() {
        if let Some(reply) = bios::try_run(bios::command(0x02, 0x0F, &[0xFF])) {
            if let Some(v) = bios::byte(&reply, 1) {
                return v != 0;
            }
        }
    }
    if let Some(pnp_off) = registry::read_hkcu_flag(H_SUPER_KEY, "Touchpad.PnpDisabled") {
        return !pnp_off;
    }
    registry::read_hkcu_dword(PTP_KEY, "Status").unwrap_or(1) != 0
}

fn set_touchpad_pnp(enabled: bool) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let verb = if enabled {
        "Enable-PnpDevice"
    } else {
        "Disable-PnpDevice"
    };
    let ps = format!(
        "$devs = Get-PnpDevice -Class HIDClass -ErrorAction SilentlyContinue | \
         Where-Object {{ $_.HardwareID -contains 'HID_DEVICE_UP:000D_U:0005' }}; \
         if (-not $devs) {{ exit 2 }}; \
         foreach ($d in $devs) {{ {verb} -InstanceId $d.InstanceId -Confirm:$false -ErrorAction Stop }}"
    );
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("Failed to toggle touchpad device: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            "Touchpad HID device not found.".into()
        } else {
            stderr
        });
    }
    let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Touchpad.PnpDisabled", Some(!enabled));
    Ok(())
}

pub fn set_touchpad_enabled(enabled: bool) -> Result<(), String> {
    // Primary: hardware toggle via BIOS (`02 10 <0|1>`, HNSDK_SetTouchpadState)
    let bios_res = bios::run(bios::command(
        0x02,
        0x10,
        &[if enabled { 1 } else { 0 }],
    ));
    let res = match bios_res {
        Ok(_) => {
            let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Touchpad.PnpDisabled", None);
            Ok(())
        }
        Err(bios::BiosError::Refused(_, _)) => set_touchpad_pnp(enabled),
        Err(e) => Err(e.to_string()),
    };
    if res.is_ok() {
        let _ = registry::write_hkcu_dword(PTP_KEY, "Status", Some(if enabled { 1 } else { 0 }));
        notify_touchpad_settings_changed();
    }
    res
}

pub fn is_touchpad_disable_with_mouse() -> bool {
    registry::read_hkcu_flag(H_SUPER_KEY, "Touchpad.DisableWithMouse").unwrap_or(false)
}

pub fn set_touchpad_disable_with_mouse(disable_with_mouse: bool) -> Result<(), String> {
    let _ = registry::write_hkcu_flag(
        H_SUPER_KEY,
        "Touchpad.DisableWithMouse",
        Some(disable_with_mouse),
    );
    let _ = registry::write_hkcu_dword(
        PTP_KEY,
        "LeaveOnWithMouse",
        Some(if disable_with_mouse { 0 } else { 1 }),
    );
    notify_touchpad_settings_changed();
    if disable_with_mouse {
        sync_touchpad_with_mouse(false);
    } else if !is_touchpad_enabled() {
        let _ = set_touchpad_enabled(true);
    }
    Ok(())
}

/// Returns true if a physical external USB / 2.4GHz / Bluetooth mouse is currently connected,
/// excluding built-in I2C/ACPI touchpads and virtual `ROOT\` mouse drivers.
pub fn has_external_mouse() -> bool {
    use windows::Win32::UI::Input::{
        GetRawInputDeviceInfoW, GetRawInputDeviceList, RAWINPUTDEVICELIST, RIDI_DEVICENAME,
        RIM_TYPEMOUSE,
    };

    let mut count = 0u32;
    let elem_size = std::mem::size_of::<RAWINPUTDEVICELIST>() as u32;
    unsafe {
        if GetRawInputDeviceList(None, &mut count, elem_size) == u32::MAX || count == 0 {
            return false;
        }
    }
    let mut list = vec![RAWINPUTDEVICELIST::default(); count as usize];
    let got = unsafe { GetRawInputDeviceList(Some(list.as_mut_ptr()), &mut count, elem_size) };
    if got == u32::MAX {
        return false;
    }
    for dev in &list[..(got as usize).min(list.len())] {
        if dev.dwType != RIM_TYPEMOUSE {
            continue;
        }
        let mut chars = 0u32;
        unsafe {
            let _ = GetRawInputDeviceInfoW(dev.hDevice, RIDI_DEVICENAME, None, &mut chars);
        }
        if chars == 0 || chars > 1024 {
            continue;
        }
        let mut buf = vec![0u16; chars as usize];
        let r = unsafe {
            GetRawInputDeviceInfoW(
                dev.hDevice,
                RIDI_DEVICENAME,
                Some(buf.as_mut_ptr() as *mut _),
                &mut chars,
            )
        };
        if r == u32::MAX {
            continue;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let name = String::from_utf16_lossy(&buf[..len]).to_ascii_uppercase();
        if is_external_mouse_path(&name) {
            return true;
        }
    }
    false
}

fn is_external_mouse_path(upper_path: &str) -> bool {
    if upper_path.contains("#ROOT#") || upper_path.starts_with(r"\\?\ROOT#") {
        return false;
    }
    for builtin in ["VEN_", "ACPI", "PNP", "FT3538", "FTSC", "ELAN", "SYNA", "GXTP", "MSFT0001"] {
        if upper_path.contains(builtin) {
            return false;
        }
    }
    upper_path.contains("VID_")
        || upper_path.contains("BTHENUM")
        || upper_path.contains("BTHLEDEVICE")
        || upper_path.contains("00001812")
}

/// Applies the "disable touchpad when external mouse is connected" rule via BIOS `02 10`.
/// Returns `Some(new_enabled)` if the hardware touchpad state was changed.
pub fn sync_touchpad_with_mouse(show_osd: bool) -> Option<bool> {
    if !is_touchpad_disable_with_mouse() || !win32::is_elevated() {
        return None;
    }
    let mouse_present = has_external_mouse();
    let desired_enabled = !mouse_present;
    let current_enabled = is_touchpad_enabled();
    if desired_enabled == current_enabled {
        return None;
    }
    if set_touchpad_enabled(desired_enabled).is_ok() {
        if show_osd {
            crate::ui::osd_window::post_popup(
                if desired_enabled {
                    crate::ui::osd_window::PopupIcon::Touchpad
                } else {
                    crate::ui::osd_window::PopupIcon::TouchpadOff
                },
                crate::i18n::t(if desired_enabled {
                    "Touchpad on"
                } else {
                    "Touchpad off"
                }),
                None,
                None,
            );
        }
        return Some(desired_enabled);
    }
    None
}

fn notify_touchpad_settings_changed() {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        SendMessageTimeoutW, SystemParametersInfoW, HWND_BROADCAST, SMTO_ABORTIFHUNG,
        SPIF_SENDCHANGE, SPI_SETMOUSE, WM_SETTINGCHANGE,
    };
    unsafe {
        let param: Vec<u16> = "PrecisionTouchPad".encode_utf16().chain(Some(0)).collect();
        let _ = SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            WPARAM(0),
            LPARAM(param.as_ptr() as isize),
            SMTO_ABORTIFHUNG,
            200,
            None,
        );
        let _ = SystemParametersInfoW(SPI_SETMOUSE, 0, None, SPIF_SENDCHANGE);
    }
}

pub fn is_vbs_enabled() -> bool {
    let vbs = read_hklm_dword(VBS_KEY, "EnableVirtualizationBasedSecurity").unwrap_or(0);
    let hvci = read_hklm_dword(HVCI_KEY, "Enabled").unwrap_or(0);
    vbs != 0 || hvci != 0
}

pub fn set_vbs_enabled(enabled: bool) -> Result<(), String> {
    let v = if enabled { 1 } else { 0 };
    write_hklm_dword(VBS_KEY, "EnableVirtualizationBasedSecurity", v)?;
    let _ = write_hklm_dword(HVCI_KEY, "Enabled", v);
    Ok(())
}

static WIFI_CACHE: std::sync::Mutex<Option<(Option<bool>, std::time::Instant)>> =
    std::sync::Mutex::new(None);

fn invalidate_wifi_cache() {
    if let Ok(mut g) = WIFI_CACHE.lock() {
        *g = None;
    }
}

/// Returns `Some(true)` if a physical Wi-Fi adapter (`NdisPhysicalMediumNative802_11 == 9`)
/// is administratively enabled, `Some(false)` if disabled, or `None` if no Wi-Fi adapter exists.
/// Uses native `iphlpapi.dll!GetIfTable2` (< 1 ms, zero child processes, locale-independent).
pub fn is_wifi_enabled() -> Option<bool> {
    if let Ok(g) = WIFI_CACHE.lock() {
        if let Some((val, at)) = *g {
            if at.elapsed() < std::time::Duration::from_secs(5) {
                return val;
            }
        }
    }
    let val = query_wifi_enabled_native();
    if let Ok(mut g) = WIFI_CACHE.lock() {
        *g = Some((val, std::time::Instant::now()));
    }
    val
}

const MIB_IF_ROW2_SIZE: usize = 1352;
const OFF_PHYSICAL_MEDIUM: usize = 1140;
const OFF_FLAGS: usize = 1152;
const OFF_ADMIN_STATUS: usize = 1160;
const NDIS_PHYSICAL_MEDIUM_NATIVE_802_11: u32 = 9;
const NET_IF_ADMIN_STATUS_UP: u32 = 1;

fn parse_mib_if_row2_wifi(row: &[u8]) -> Option<bool> {
    if row.len() < MIB_IF_ROW2_SIZE {
        return None;
    }
    let phys_med = u32::from_ne_bytes(
        row[OFF_PHYSICAL_MEDIUM..OFF_PHYSICAL_MEDIUM + 4]
            .try_into()
            .ok()?,
    );
    let is_hw = (row[OFF_FLAGS] & 1) != 0;
    if phys_med != NDIS_PHYSICAL_MEDIUM_NATIVE_802_11 || !is_hw {
        return None;
    }
    let admin = u32::from_ne_bytes(
        row[OFF_ADMIN_STATUS..OFF_ADMIN_STATUS + 4]
            .try_into()
            .ok()?,
    );
    Some(admin == NET_IF_ADMIN_STATUS_UP)
}

fn query_wifi_enabled_native() -> Option<bool> {
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    type GetIfTable2Fn = unsafe extern "system" fn(*mut *mut u8) -> u32;
    type FreeMibTableFn = unsafe extern "system" fn(*mut u8);

    unsafe {
        let hmod = LoadLibraryW(windows::core::w!("iphlpapi.dll")).ok()?;
        let get_tbl: GetIfTable2Fn =
            std::mem::transmute(GetProcAddress(hmod, windows::core::s!("GetIfTable2"))?);
        let free_tbl: FreeMibTableFn =
            std::mem::transmute(GetProcAddress(hmod, windows::core::s!("FreeMibTable"))?);

        let mut tbl: *mut u8 = std::ptr::null_mut();
        if get_tbl(&mut tbl) != 0 || tbl.is_null() {
            return None;
        }
        let num = *(tbl as *const u32) as usize;
        let base = tbl.add(8);
        let mut found = false;
        let mut any_up = false;
        for i in 0..num {
            let row = std::slice::from_raw_parts(base.add(i * MIB_IF_ROW2_SIZE), MIB_IF_ROW2_SIZE);
            if let Some(up) = parse_mib_if_row2_wifi(row) {
                found = true;
                if up {
                    any_up = true;
                    break;
                }
            }
        }
        free_tbl(tbl);
        if found { Some(any_up) } else { None }
    }
}

pub fn set_wifi_enabled(enabled: bool) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let verb = if enabled {
        "Enable-NetAdapter"
    } else {
        "Disable-NetAdapter"
    };
    let ps = format!(
        "$a = Get-NetAdapter -Physical -ErrorAction SilentlyContinue | Where-Object {{ $_.NdisPhysicalMedium -eq 9 }}; \
         if (-not $a) {{ exit 2 }}; \
         foreach ($n in $a) {{ {verb} -Name $n.Name -Confirm:$false -ErrorAction Stop }}"
    );
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("Failed to toggle Wi-Fi adapter: {e}"))?;
    invalidate_wifi_cache();
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            "Wi-Fi adapter not found.".into()
        } else {
            stderr
        });
    }
    if let Ok(mut g) = WIFI_CACHE.lock() {
        *g = Some((Some(enabled), std::time::Instant::now()));
    }
    Ok(())
}

pub fn toggle_wifi() -> Result<bool, String> {
    invalidate_wifi_cache();
    let cur = is_wifi_enabled().ok_or_else(|| "Wi-Fi adapter not found.".to_string())?;
    let next = !cur;
    set_wifi_enabled(next)?;
    Ok(next)
}

/// Decodes BIOS `GPLO` (`0x06 0x1E`) response for "Power on by opening lid".
pub fn decode_lid_power_on(reply: &[u8]) -> Option<bool> {
    if reply.len() < 2 || reply[0] != 0 {
        return None;
    }
    match reply[1] {
        1 => Some(true),
        0 => Some(false),
        _ => None,
    }
}

/// Probes and reads BIOS `GPLO` (`0x06 0x1E`) — "Power on when opening lid".
/// Returns `(supported, enabled)`.
pub fn read_lid_power_on() -> (bool, bool) {
    use std::sync::OnceLock;
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    if !win32::is_elevated() {
        let sup = registry::read_hkcu_flag(H_SUPER_KEY, "LidPowerOn.Supported").unwrap_or(false);
        let en = registry::read_hkcu_flag(H_SUPER_KEY, "LidPowerOn.Enabled").unwrap_or(false);
        return (sup, en);
    }
    if let Some(&false) = SUPPORTED.get() {
        return (false, false);
    }
    match bios::try_run(bios::command(0x06, 0x1E, &[])).and_then(|r| decode_lid_power_on(&r)) {
        Some(en) => {
            let _ = SUPPORTED.set(true);
            let _ = registry::write_hkcu_flag(H_SUPER_KEY, "LidPowerOn.Supported", Some(true));
            let _ = registry::write_hkcu_flag(H_SUPER_KEY, "LidPowerOn.Enabled", Some(en));
            (true, en)
        }
        None => {
            let _ = SUPPORTED.set(false);
            let _ = registry::write_hkcu_flag(H_SUPER_KEY, "LidPowerOn.Supported", Some(false));
            (false, false)
        }
    }
}

/// Sets BIOS `SPLO` (`0x06 0x1D`) — "Power on when opening lid".
pub fn set_lid_power_on(enabled: bool) -> Result<(), String> {
    let arg = if enabled { 1u8 } else { 0u8 };
    bios::run(bios::command(0x06, 0x1D, &[arg])).map_err(|e| e.to_string())?;
    let _ = registry::write_hkcu_flag(H_SUPER_KEY, "LidPowerOn.Supported", Some(true));
    let _ = registry::write_hkcu_flag(H_SUPER_KEY, "LidPowerOn.Enabled", Some(enabled));
    Ok(())
}

/// Returns stored BIOS Power Unlock (`0x04 0x0F`) state.
pub fn is_power_unlock_enabled() -> bool {
    registry::read_hkcu_flag(H_SUPER_KEY, "Power.Unlock").unwrap_or(false)
}

/// Sets BIOS Power Unlock (`0x04 0x0F`, arg `1` = enabled, `0` = disabled).
pub fn set_power_unlock(enabled: bool) -> Result<(), String> {
    let arg = if enabled { 1u8 } else { 0u8 };
    bios::run(bios::command(0x04, 0x0F, &[arg])).map_err(|e| e.to_string())?;
    let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Power.Unlock", Some(enabled));
    let _ = crate::features::performance_mode::sync_from_bios();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_external_mice_and_ignores_builtin_touchpads() {
        assert!(is_external_mouse_path(r"\\?\HID#VID_046D&PID_C548&MI_01#7&1234"));
        assert!(is_external_mouse_path(r"\\?\HID#BTHENUM#DEV_001122334455"));
        assert!(is_external_mouse_path(r"\\?\HID#BTHLEDEVICE#{00001812-0000-1000}"));
        assert!(!is_external_mouse_path(r"\\?\ROOT#RDP_MOU#0000"));
        assert!(!is_external_mouse_path(r"\\?\HID#VEN_GXTP&DEV_7863&COL01"));
        assert!(!is_external_mouse_path(r"\\?\HID#ELAN0678&COL02"));
        assert!(!is_external_mouse_path(r"\\?\HID#SYNA32A1&COL01"));
        assert!(!is_external_mouse_path(r"\\?\HID#MSFT0001&COL01"));
    }

    #[test]
    fn parses_mib_if_row2_hardware_wifi_and_ignores_virtual_adapters() {
        let mut row = vec![0u8; MIB_IF_ROW2_SIZE];
        row[OFF_PHYSICAL_MEDIUM..OFF_PHYSICAL_MEDIUM + 4]
            .copy_from_slice(&NDIS_PHYSICAL_MEDIUM_NATIVE_802_11.to_ne_bytes());
        row[OFF_ADMIN_STATUS..OFF_ADMIN_STATUS + 4]
            .copy_from_slice(&NET_IF_ADMIN_STATUS_UP.to_ne_bytes());

        // Virtual Wi-Fi Direct adapter (HardwareInterface bit 0 = 0) must be ignored
        row[OFF_FLAGS] = 0;
        assert_eq!(parse_mib_if_row2_wifi(&row), None);

        // Real hardware Wi-Fi adapter UP
        row[OFF_FLAGS] = 1;
        assert_eq!(parse_mib_if_row2_wifi(&row), Some(true));

        // Real hardware Wi-Fi adapter DOWN (AdminStatus = 2)
        row[OFF_ADMIN_STATUS..OFF_ADMIN_STATUS + 4].copy_from_slice(&2u32.to_ne_bytes());
        assert_eq!(parse_mib_if_row2_wifi(&row), Some(false));

        // Non-Wi-Fi physical medium (Ethernet = 14) must be ignored
        row[OFF_PHYSICAL_MEDIUM..OFF_PHYSICAL_MEDIUM + 4].copy_from_slice(&14u32.to_ne_bytes());
        assert_eq!(parse_mib_if_row2_wifi(&row), None);

        // Truncated buffer must return None safely
        assert_eq!(parse_mib_if_row2_wifi(&row[..100]), None);
    }

    #[test]
    fn decodes_lid_power_on_gplo_replies() {
        assert_eq!(decode_lid_power_on(&[0x00, 0x01]), Some(true));
        assert_eq!(decode_lid_power_on(&[0x00, 0x00]), Some(false));
        assert_eq!(decode_lid_power_on(&[0x00, 0x02]), None);
        assert_eq!(decode_lid_power_on(&[0x01, 0x01]), None);
        assert_eq!(decode_lid_power_on(&[]), None);
    }
}
