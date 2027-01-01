use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::ptr::null_mut;
use windows::core::{GUID, PCWSTR};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_DevNode_Status, CM_Get_Device_Interface_ListW, CM_Get_Device_Interface_List_SizeW,
    CM_Locate_DevNodeW, CM_GET_DEVICE_INTERFACE_LIST_PRESENT, CM_LOCATE_DEVNODE_NORMAL,
    CR_BUFFER_SMALL, CR_SUCCESS,
};
use windows::Win32::Devices::Display::{
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
    DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
};
use windows::Win32::Devices::HumanInterfaceDevice::{
    HidD_FreePreparsedData, HidD_GetAttributes, HidD_GetHidGuid, HidD_GetPreparsedData,
    HidP_GetCaps, HIDD_ATTRIBUTES, HIDP_CAPS, HIDP_STATUS_SUCCESS,
};
use windows::Win32::Foundation::{
    CloseHandle, FreeLibrary, HANDLE, HMODULE, HWND, INVALID_HANDLE_VALUE, LUID,
};

/// RAII wrapper for dynamically loaded DLL handles (`FreeLibrary` on drop).
pub struct LibGuard(pub HMODULE);

impl LibGuard {
    #[inline]
    pub fn as_raw(&self) -> HMODULE {
        self.0
    }
}

impl Drop for LibGuard {
    fn drop(&mut self) {
        if !self.0 .0.is_null() {
            unsafe {
                let _ = FreeLibrary(self.0);
            }
        }
    }
}
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE,
};
use windows::Win32::Graphics::Gdi::{
    ChangeDisplaySettingsExW, EnumDisplaySettingsW, CDS_TYPE, CDS_UPDATEREGISTRY, DEVMODEW,
    DM_BITSPERPEL, DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH, ENUM_CURRENT_SETTINGS,
};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDriveStringsW, WriteFile,
    FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, SetDefaultDllDirectories, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows::Win32::System::Power::{
    GetSystemPowerStatus, SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED,
    ES_SYSTEM_REQUIRED, SYSTEM_POWER_STATUS,
};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcessToken, ProcessImageLoadPolicy, ProcessRedirectionTrustPolicy,
    SetProcessMitigationPolicy,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use super::registry;

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

pub fn apply_process_hardening(elevated: bool, restrict_dlls: bool) {
    unsafe {
        if restrict_dlls {
            let _ = SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
        }
        if elevated {
            // PreferSystem32Images = 0x4
            let images: u32 = 0x4;
            let _ = SetProcessMitigationPolicy(
                ProcessImageLoadPolicy,
                &images as *const u32 as *const _,
                std::mem::size_of::<u32>(),
            );
            // EnforceRedirectionTrust = 0x1
            let trust: u32 = 0x1;
            let _ = SetProcessMitigationPolicy(
                ProcessRedirectionTrustPolicy,
                &trust as *const u32 as *const _,
                std::mem::size_of::<u32>(),
            );
        }
    }
}

pub fn is_elevated() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut returned = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

/// Returns true if the current process belongs to the active Windows console session
/// (prevents background Fast-User-Switching sessions from handling global WMI/power events).
pub fn is_active_console_session() -> bool {
    #[link(name = "kernel32")]
    extern "system" {
        fn ProcessIdToSessionId(dw_process_id: u32, p_session_id: *mut u32) -> i32;
        fn WTSGetActiveConsoleSessionId() -> u32;
    }

    unsafe {
        let active = WTSGetActiveConsoleSessionId();
        if active == 0xFFFF_FFFF {
            return true;
        }
        let mut mine = 0u32;
        if ProcessIdToSessionId(std::process::id(), &mut mine) == 0 {
            return true;
        }
        mine == active
    }
}

pub fn spawn_elevated_self(args: &str) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let exe_str = exe.to_string_lossy();
    let verb = to_wide("runas");
    let file = to_wide(&exe_str);
    let params = to_wide(args);
    let res = unsafe {
        ShellExecuteW(
            HWND::default(),
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            if args.is_empty() {
                PCWSTR::null()
            } else {
                PCWSTR(params.as_ptr())
            },
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    (res.0 as isize) > 32
}

/// Launches another mode of the current executable preserving current token/elevation (no UAC).
pub fn spawn_self(args: &str) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let exe_str = exe.to_string_lossy();
    let verb = to_wide("open");
    let file = to_wide(&exe_str);
    let params = to_wide(args);
    let res = unsafe {
        ShellExecuteW(
            HWND::default(),
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            if args.is_empty() {
                PCWSTR::null()
            } else {
                PCWSTR(params.as_ptr())
            },
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    (res.0 as isize) > 32
}

pub fn run_elevated_action(name: &str, value: &str) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("Executable path unknown: {e}"))?;
    let exe_str = exe.to_string_lossy();
    let args = format!("--set-{name} \"{value}\"");
    let verb = to_wide("runas");
    let file = to_wide(&exe_str);
    let params = to_wide(&args);
    let res = unsafe {
        ShellExecuteW(
            HWND::default(),
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR(params.as_ptr()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if (res.0 as isize) <= 32 {
        return Err("UAC prompt was cancelled or failed to start".into());
    }
    Ok(())
}

pub fn open_target_via_shell(target: &str) -> Result<(), String> {
    let verb = to_wide("open");
    let file = to_wide(target);
    let res = unsafe {
        ShellExecuteW(
            HWND::default(),
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if (res.0 as isize) <= 32 {
        return Err(format!("Failed to open {target}"));
    }
    Ok(())
}

pub fn is_system_dark_mode() -> bool {
    registry::read_hkcu_dword(
        r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
        "AppsUseLightTheme",
    )
    .map(|v| v == 0)
    .unwrap_or(false)
}

/// Applies Windows 11 DWM Acrylic / Mica backdrop & dark title/border attribute on an HWND.
pub fn apply_dwm_backdrop(hwnd_val: isize, dark: bool, backdrop: &str) {
    let hwnd = HWND(hwnd_val as *mut _);
    let dark_val: i32 = if dark { 1 } else { 0 };
    // DWMSBT_NONE = 1, DWMSBT_MAINWINDOW (Mica) = 2, DWMSBT_TRANSIENTWINDOW (Acrylic) = 3, DWMSBT_TABBEDWINDOW = 4
    let sb_val: i32 = match backdrop {
        "mica" => 2,
        "tabbed" => 4,
        "none" => 1,
        _ => 3,
    };
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark_val as *const i32 as *const _,
            std::mem::size_of::<i32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            &sb_val as *const i32 as *const _,
            std::mem::size_of::<i32>() as u32,
        );
    }
}

// ---- Power & Execution State ----

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemBatteryStatus {
    pub plugged_in: bool,
    pub charging: bool,
    pub percent: Option<u8>,
    pub seconds_left: Option<u32>,
}

pub fn system_power_status() -> SystemBatteryStatus {
    let mut status = SYSTEM_POWER_STATUS::default();
    if unsafe { GetSystemPowerStatus(&mut status) }.is_err() {
        return SystemBatteryStatus {
            plugged_in: true,
            charging: false,
            percent: None,
            seconds_left: None,
        };
    }
    let plugged_in = status.ACLineStatus != 0;
    let charging = status.BatteryFlag != 255 && (status.BatteryFlag & 8) != 0;
    let percent = if status.BatteryLifePercent <= 100 {
        Some(status.BatteryLifePercent)
    } else {
        None
    };
    let seconds_left = if status.BatteryLifeTime > 0 && status.BatteryLifeTime != u32::MAX {
        Some(status.BatteryLifeTime)
    } else {
        None
    };
    SystemBatteryStatus {
        plugged_in,
        charging,
        percent,
        seconds_left,
    }
}

pub fn set_keep_awake_state(active: bool, keep_screen_on: bool) {
    let flags = if active {
        if keep_screen_on {
            ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED
        } else {
            ES_CONTINUOUS | ES_SYSTEM_REQUIRED
        }
    } else {
        ES_CONTINUOUS
    };
    unsafe {
        let _ = SetThreadExecutionState(flags);
    }
}

// ---- Battery Health IOCTLs ----

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatteryHealth {
    pub designed_mwh: u32,
    pub full_mwh: u32,
    pub cycles: Option<u32>,
    pub health_percent: u32,
}

#[repr(C)]
struct BatteryQueryInfo {
    tag: u32,
    level: i32,
    at_rate: i32,
}

#[repr(C)]
#[derive(Default)]
struct BatteryInformation {
    capabilities: u32,
    technology: u8,
    r1: u8,
    r2: u8,
    r3: u8,
    chemistry: u32,
    designed_capacity: u32,
    full_charged_capacity: u32,
    default_alert1: u32,
    default_alert2: u32,
    critical_bias: u32,
    cycle_count: u32,
}

const GUID_DEVICE_BATTERY: GUID = GUID::from_u128(0x72631e54_78a4_11d0_bcf7_00aa00b7b32a);
const IOCTL_BATTERY_QUERY_TAG: u32 = 0x294040;
const IOCTL_BATTERY_QUERY_INFORMATION: u32 = 0x294044;

pub fn read_battery_health() -> Option<BatteryHealth> {
    let paths = device_interface_paths(&GUID_DEVICE_BATTERY);
    for path in paths {
        let wpath = to_wide(&path);
        let Ok(handle) = (unsafe {
            CreateFileW(
                PCWSTR(wpath.as_ptr()),
                0x80000000, // GENERIC_READ
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        }) else {
            continue;
        };
        if handle == INVALID_HANDLE_VALUE {
            continue;
        }
        let mut wait: u32 = 0;
        let mut tag: u32 = 0;
        let mut returned: u32 = 0;
        let tag_ok = unsafe {
            DeviceIoControl(
                handle,
                IOCTL_BATTERY_QUERY_TAG,
                Some(&mut wait as *mut u32 as *const _),
                4,
                Some(&mut tag as *mut u32 as *mut _),
                4,
                Some(&mut returned),
                None,
            )
            .is_ok()
        };
        if !tag_ok || tag == 0 {
            unsafe {
                let _ = CloseHandle(handle);
            }
            continue;
        }
        let query = BatteryQueryInfo {
            tag,
            level: 0,
            at_rate: 0,
        };
        let mut info = BatteryInformation::default();
        let info_ok = unsafe {
            DeviceIoControl(
                handle,
                IOCTL_BATTERY_QUERY_INFORMATION,
                Some(&query as *const _ as *const _),
                std::mem::size_of::<BatteryQueryInfo>() as u32,
                Some(&mut info as *mut _ as *mut _),
                std::mem::size_of::<BatteryInformation>() as u32,
                Some(&mut returned),
                None,
            )
            .is_ok()
        };
        unsafe {
            let _ = CloseHandle(handle);
        }
        if info_ok
            && info.designed_capacity > 0
            && info.designed_capacity != u32::MAX
            && info.full_charged_capacity > 0
            && info.full_charged_capacity != u32::MAX
        {
            let pct = ((info.full_charged_capacity as f64 / info.designed_capacity as f64) * 100.0)
                .round() as u32;
            let cycles = if info.cycle_count == 0 || info.cycle_count == u32::MAX {
                None
            } else {
                Some(info.cycle_count)
            };
            return Some(BatteryHealth {
                designed_mwh: info.designed_capacity,
                full_mwh: info.full_charged_capacity,
                cycles,
                health_percent: pct,
            });
        }
    }
    None
}

// ---- Device interfaces & HID ----

pub fn device_interface_paths(class_guid: &GUID) -> Vec<String> {
    for _ in 0..3 {
        let mut len: u32 = 0;
        let cr = unsafe {
            CM_Get_Device_Interface_List_SizeW(
                &mut len,
                class_guid,
                PCWSTR::null(),
                CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
            )
        };
        if cr != CR_SUCCESS || len == 0 {
            break;
        }
        let mut buf = vec![0u16; len as usize];
        let cr = unsafe {
            CM_Get_Device_Interface_ListW(
                class_guid,
                PCWSTR::null(),
                &mut buf,
                CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
            )
        };
        if cr == CR_SUCCESS {
            return split_multi_wide(&buf);
        }
        if cr != CR_BUFFER_SMALL {
            break;
        }
    }
    Vec::new()
}

fn split_multi_wide(buf: &[u16]) -> Vec<String> {
    let mut items = Vec::new();
    let mut i = 0;
    while i < buf.len() && buf[i] != 0 {
        let start = i;
        while i < buf.len() && buf[i] != 0 {
            i += 1;
        }
        items.push(String::from_utf16_lossy(&buf[start..i]));
        i += 1;
    }
    items
}

#[derive(Clone, Debug)]
pub struct HidDeviceInfo {
    pub path: String,
    pub vendor_id: u16,
    pub product_id: u16,
    pub usage_page: u16,
    pub usage: u16,
    pub input_report_len: u16,
    pub output_report_len: u16,
}

pub fn list_present_hid() -> Vec<HidDeviceInfo> {
    let hid_guid = unsafe { HidD_GetHidGuid() };
    let mut out = Vec::new();
    for path in device_interface_paths(&hid_guid) {
        let wpath = to_wide(&path);
        let Ok(handle) = (unsafe {
            CreateFileW(
                PCWSTR(wpath.as_ptr()),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        }) else {
            continue;
        };
        if handle == INVALID_HANDLE_VALUE {
            continue;
        }
        let mut attrs = HIDD_ATTRIBUTES {
            Size: std::mem::size_of::<HIDD_ATTRIBUTES>() as u32,
            ..Default::default()
        };
        let ok = unsafe { HidD_GetAttributes(handle, &mut attrs).as_bool() };
        let mut caps = HIDP_CAPS::default();
        let mut has_caps = false;
        if ok {
            let mut preparsed = Default::default();
            if unsafe { HidD_GetPreparsedData(handle, &mut preparsed).as_bool() } {
                if unsafe { HidP_GetCaps(preparsed, &mut caps) } == HIDP_STATUS_SUCCESS {
                    has_caps = true;
                }
                unsafe {
                    let _ = HidD_FreePreparsedData(preparsed);
                }
            }
        }
        unsafe {
            let _ = CloseHandle(handle);
        }
        if ok && has_caps {
            out.push(HidDeviceInfo {
                path,
                vendor_id: attrs.VendorID,
                product_id: attrs.ProductID,
                usage_page: caps.UsagePage,
                usage: caps.Usage,
                input_report_len: caps.InputReportByteLength,
                output_report_len: caps.OutputReportByteLength,
            });
        }
    }
    out
}

pub fn write_hid_output_report(path: &str, report: &[u8]) -> Result<(), String> {
    let wpath = to_wide(path);
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wpath.as_ptr()),
            0x40000000, // GENERIC_WRITE
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }
    .map_err(|e| format!("Failed to open HID device: {e}"))?;
    if handle == INVALID_HANDLE_VALUE {
        return Err("Failed to open HID device".into());
    }
    let mut written = 0u32;
    let res = unsafe { WriteFile(handle, Some(report), Some(&mut written), None) };
    unsafe {
        let _ = CloseHandle(handle);
    }
    res.map_err(|e| format!("HID write failed: {e}"))?;
    if written as usize != report.len() {
        return Err(format!("Short HID write: {written} / {}", report.len()));
    }
    Ok(())
}

pub fn devnode_problem_of(instance_id: &str) -> Option<u32> {
    use windows::Win32::Devices::DeviceAndDriverInstallation::{CM_DEVNODE_STATUS_FLAGS, CM_PROB};
    let wid = to_wide(instance_id);
    let mut devinst = 0u32;
    if unsafe { CM_Locate_DevNodeW(&mut devinst, PCWSTR(wid.as_ptr()), CM_LOCATE_DEVNODE_NORMAL) }
        != CR_SUCCESS
    {
        return None;
    }
    let mut status = CM_DEVNODE_STATUS_FLAGS(0);
    let mut problem = CM_PROB(0);
    if unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, devinst, 0) } != CR_SUCCESS {
        return None;
    }
    Some(problem.0)
}

// ---- RAM, Storage, NVML, Display ----

pub fn read_cpu_load_percent() -> Option<u8> {
    use std::sync::Mutex;
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::GetSystemTimes;

    static PREV: Mutex<Option<(u64, u64, u64)>> = Mutex::new(None);
    static LAST_PCT: Mutex<Option<u8>> = Mutex::new(None);

    let ft_to_u64 = |ft: FILETIME| ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64);
    let mut idle = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    if unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)) }.is_err() {
        return *LAST_PCT.lock().unwrap_or_else(|e| e.into_inner());
    }
    let cur = (ft_to_u64(idle), ft_to_u64(kernel), ft_to_u64(user));
    let mut prev = PREV.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((pi, pk, pu)) = *prev {
        let di = cur.0.saturating_sub(pi);
        let dk = cur.1.saturating_sub(pk);
        let du = cur.2.saturating_sub(pu);
        let total = dk.saturating_add(du);
        if total > 0 {
            let busy = total.saturating_sub(di);
            let pct = ((busy as f64 / total as f64) * 100.0)
                .round()
                .clamp(0.0, 100.0) as u8;
            *prev = Some(cur);
            let mut last = LAST_PCT.lock().unwrap_or_else(|e| e.into_inner());
            *last = Some(pct);
            return Some(pct);
        }
    } else {
        *prev = Some(cur);
    }
    *LAST_PCT.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn total_ram_gb() -> Option<u32> {
    let mut kb: u64 = 0;
    if unsafe {
        windows::Win32::System::SystemInformation::GetPhysicallyInstalledSystemMemory(&mut kb)
    }
    .is_ok()
        && kb > 0
    {
        let gb = (kb as f64 / (1024.0 * 1024.0)).round() as u32;
        return Some(gb.max(1));
    }
    let mut mem = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    if unsafe { GlobalMemoryStatusEx(&mut mem) }.is_err() || mem.ullTotalPhys == 0 {
        return None;
    }
    let gb = (mem.ullTotalPhys as f64 / (1024.0 * 1024.0 * 1024.0)).ceil() as u32;
    Some(gb.max(1))
}

pub fn total_fixed_storage_text() -> Option<String> {
    let mut buf = [0u16; 512];
    let len = unsafe { GetLogicalDriveStringsW(Some(&mut buf)) };
    if len == 0 {
        return None;
    }
    let drives = split_multi_wide(&buf[..len as usize]);
    let mut total_bytes: u64 = 0;
    for drv in drives {
        let wdrv = to_wide(&drv);
        // DRIVE_FIXED = 3
        if unsafe { GetDriveTypeW(PCWSTR(wdrv.as_ptr())) } != 3 {
            continue;
        }
        let mut total_number_of_bytes = 0u64;
        if unsafe {
            GetDiskFreeSpaceExW(
                PCWSTR(wdrv.as_ptr()),
                None,
                Some(&mut total_number_of_bytes),
                None,
            )
        }
        .is_ok()
        {
            total_bytes = total_bytes.saturating_add(total_number_of_bytes);
        }
    }
    if total_bytes == 0 {
        return None;
    }
    let gb = total_bytes as f64 / 1_000_000_000.0;
    if gb >= 900.0 {
        let tb = (gb / 1000.0 * 10.0).round() / 10.0;
        if (tb.fract()).abs() < 0.05 {
            Some(format!("{} TB", tb as u32))
        } else {
            Some(format!("{tb:.1} TB"))
        }
    } else {
        Some(format!("{} GB", gb.round() as u32))
    }
}

type NvmlInit = unsafe extern "C" fn() -> i32;
type NvmlShutdown = unsafe extern "C" fn() -> i32;
type NvmlGetHandle = unsafe extern "C" fn(u32, *mut *mut std::ffi::c_void) -> i32;
type NvmlGetTemp = unsafe extern "C" fn(*mut std::ffi::c_void, u32, *mut u32) -> i32;
type NvmlGetPower = unsafe extern "C" fn(*mut std::ffi::c_void, *mut u32) -> i32;
type NvmlGetClock = unsafe extern "C" fn(*mut std::ffi::c_void, u32, *mut u32) -> i32;
type NvmlGetUtil = unsafe extern "C" fn(*mut std::ffi::c_void, *mut NvmlUtilization) -> i32;
type NvmlGetMemoryInfo = unsafe extern "C" fn(*mut std::ffi::c_void, *mut NvmlMemory) -> i32;
type NvmlGetFieldValues =
    unsafe extern "C" fn(*mut std::ffi::c_void, i32, *mut NvmlFieldValue) -> i32;

const NVML_FI_DEV_MEMORY_TEMP: u32 = 82;
const NVML_VALUE_TYPE_UNSIGNED_INT: u32 = 1;
const NVML_VALUE_TYPE_UNSIGNED_LONG: u32 = 2;
const NVML_VALUE_TYPE_UNSIGNED_LONG_LONG: u32 = 3;
const NVML_VALUE_TYPE_SIGNED_LONG_LONG: u32 = 4;
const NVML_VALUE_TYPE_SIGNED_INT: u32 = 5;

#[repr(C)]
#[derive(Clone, Copy, Default)]
#[allow(dead_code)]
struct NvmlFieldValue {
    field_id: u32,
    scope_id: u32,
    timestamp: i64,
    latency_usec: i64,
    value_type: u32,
    nvml_return: u32,
    value: [u8; 8],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NvmlUtilization {
    gpu: u32,
    memory: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NvmlMemory {
    total: u64,
    free: u64,
    used: u64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct NvidiaGpuTelemetry {
    pub temp_c: Option<u32>,
    pub mem_temp_c: Option<u32>,
    pub util_pct: Option<u8>,
    pub power_w: Option<f32>,
    pub clock_mhz: Option<u32>,
    pub mem_clock_mhz: Option<u32>,
    pub mem_used_mb: Option<u32>,
    pub mem_total_mb: Option<u32>,
}

#[derive(Clone, Copy)]
struct NvmlFns {
    init: NvmlInit,
    shutdown: Option<NvmlShutdown>,
    get_handle: NvmlGetHandle,
    get_temp: NvmlGetTemp,
    get_power: Option<NvmlGetPower>,
    get_clock: Option<NvmlGetClock>,
    get_util: Option<NvmlGetUtil>,
    get_mem: Option<NvmlGetMemoryInfo>,
    get_field_values: Option<NvmlGetFieldValues>,
}

struct NvmlSession {
    hmod: usize,
    fns: Option<NvmlFns>,
    loaded: bool,
    failed_at: Option<std::time::Instant>,
    last_active_at: Option<std::time::Instant>,
    dev_ptr: usize,
    initialized: bool,
}

static NVML_STATE: std::sync::Mutex<NvmlSession> = std::sync::Mutex::new(NvmlSession {
    hmod: 0,
    fns: None,
    loaded: false,
    failed_at: None,
    last_active_at: None,
    dev_ptr: 0,
    initialized: false,
});
static NVML_SUSPENDED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
const NVML_IDLE_UNLOAD: std::time::Duration = std::time::Duration::from_secs(120);
const NVML_RETRY_BACKOFF: std::time::Duration = std::time::Duration::from_secs(60);

fn shutdown_nvml_locked(st: &mut NvmlSession, unload_dll: bool) {
    if st.initialized {
        if let Some(shutdown) = st.fns.as_ref().and_then(|f| f.shutdown) {
            unsafe {
                let _ = shutdown();
            }
        }
        st.initialized = false;
        st.dev_ptr = 0;
    }
    if unload_dll && st.hmod != 0 {
        let raw = st.hmod;
        st.fns = None;
        st.loaded = false;
        st.hmod = 0;
        unsafe {
            let _ = FreeLibrary(HMODULE(raw as *mut _));
        }
    }
}

/// Releases NVML handle and DLL only when suspended or idle past `NVML_IDLE_UNLOAD`,
/// avoiding `nvmlShutdown`/`nvmlInit_v2` churn while the dGPU is actively polled.
pub fn shutdown_nvml_idle() {
    if let Ok(mut st) = NVML_STATE.lock() {
        let suspended = NVML_SUSPENDED.load(std::sync::atomic::Ordering::SeqCst);
        let stale = st
            .last_active_at
            .is_none_or(|at| at.elapsed() >= NVML_IDLE_UNLOAD);
        if suspended || stale {
            shutdown_nvml_locked(&mut st, true);
        }
    }
}

/// Schedules a single cancellable idle check after `NVML_IDLE_UNLOAD` so NVML is reliably
/// unloaded when GPU consumers (such as HUD or dashboard pages) go idle, without waking a sleeping dGPU.
pub fn note_gpu_consumer_idle() {
    use std::sync::{Condvar, Mutex, OnceLock};
    use std::time::{Duration, Instant};

    struct NvmlIdleCtrl {
        deadline: Option<Instant>,
        running: bool,
    }

    static CTRL: OnceLock<(Mutex<NvmlIdleCtrl>, Condvar)> = OnceLock::new();
    let pair = CTRL.get_or_init(|| {
        (
            Mutex::new(NvmlIdleCtrl {
                deadline: None,
                running: false,
            }),
            Condvar::new(),
        )
    });
    let mut guard = pair.0.lock().unwrap_or_else(|e| e.into_inner());
    guard.deadline = Some(Instant::now() + NVML_IDLE_UNLOAD + Duration::from_secs(2));
    if !guard.running {
        guard.running = true;
        if std::thread::Builder::new()
            .name("md-nvml-idle".into())
            .spawn(move || loop {
                let wait_dur = {
                    let mut g = pair.0.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        match g.deadline {
                            None => {
                                g = pair.1.wait(g).unwrap_or_else(|e| e.into_inner());
                            }
                            Some(dl) => {
                                let now = Instant::now();
                                if now >= dl {
                                    g.deadline = None;
                                    break None;
                                }
                                break Some(dl.saturating_duration_since(now));
                            }
                        }
                    }
                };
                if let Some(dur) = wait_dur {
                    let g = pair.0.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = pair.1.wait_timeout(g, dur);
                    continue;
                }
                shutdown_nvml_idle();
            })
            .is_err()
        {
            guard.running = false;
        }
    }
    pair.1.notify_one();
}

/// Cleanly shuts down and unloads NVML while blocking further queries during dGPU sleep
/// or transition, preventing `nvml.dll` 0xC0000005 crashes on stale device handles.
pub fn suspend_nvml() {
    NVML_SUSPENDED.store(true, std::sync::atomic::Ordering::SeqCst);
    if let Ok(mut st) = NVML_STATE.lock() {
        shutdown_nvml_locked(&mut st, true);
    }
}

/// Re-enables NVML queries after the discrete GPU has been plugged back in.
pub fn resume_nvml() {
    if let Ok(mut st) = NVML_STATE.lock() {
        st.dev_ptr = 0;
        st.initialized = false;
    }
    NVML_SUSPENDED.store(false, std::sync::atomic::Ordering::SeqCst);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DgpuPowerState {
    NotPresent,
    Active,
    Sleeping,
    Unknown,
}

impl DgpuPowerState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotPresent => "not_present",
            Self::Active => "active",
            Self::Sleeping => "sleeping",
            Self::Unknown => "unknown",
        }
    }
}

/// Parses a `CM_POWER_DATA` buffer (size >= 56 bytes) from `DEVPKEY_Device_PowerData`
/// without waking the GPU from `D3cold`.
pub fn parse_cm_power_data(buf: &[u8]) -> DgpuPowerState {
    if buf.len() < 56 {
        return DgpuPowerState::Unknown;
    }
    let pd_size = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
    if pd_size < 8 {
        return DgpuPowerState::Unknown;
    }
    // DEVICE_POWER_STATE: 0=Unspecified, 1=D0 (Active), 2=D1, 3=D2, 4=D3 (Sleep/D3cold)
    let state = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
    match state {
        1 => DgpuPowerState::Active,
        2..=4 => DgpuPowerState::Sleeping,
        _ => DgpuPowerState::Unknown,
    }
}

/// Passively reads the discrete NVIDIA GPU power state (`D0` vs `D3cold`) via
/// SetupAPI / CfgMgr32 without calling NVML, NVAPI, or WMI, so a sleeping dGPU
/// is never woken up.
pub fn read_dgpu_power_state() -> DgpuPowerState {
    use windows::Win32::Devices::DeviceAndDriverInstallation::{
        CM_Get_DevNode_Status, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo,
        SetupDiGetClassDevsW, SetupDiGetDevicePropertyW, SetupDiGetDeviceRegistryPropertyW,
        CM_DEVNODE_STATUS_FLAGS, CM_PROB, CR_SUCCESS, DIGCF_PRESENT, DN_HAS_PROBLEM, DN_STARTED,
        SPDRP_DEVICE_POWER_DATA, SPDRP_HARDWAREID, SP_DEVINFO_DATA,
    };
    use windows::Win32::Devices::Properties::{DEVPROPKEY, DEVPROPTYPE};

    let display_guid = GUID::from_u128(0x4d36e968_e325_11ce_bfc1_08002be10318);
    let power_data_key = DEVPROPKEY {
        fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
        pid: 32, // DEVPKEY_Device_PowerData
    };

    unsafe {
        let Ok(h_dev_info) =
            SetupDiGetClassDevsW(Some(&display_guid), PCWSTR::null(), None, DIGCF_PRESENT)
        else {
            return DgpuPowerState::Unknown;
        };
        if h_dev_info.is_invalid() {
            return DgpuPowerState::Unknown;
        }

        let mut result = DgpuPowerState::NotPresent;
        let mut idx = 0u32;
        loop {
            let mut dev_data = SP_DEVINFO_DATA {
                cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
                ..Default::default()
            };
            if SetupDiEnumDeviceInfo(h_dev_info, idx, &mut dev_data).is_err() {
                break;
            }
            idx += 1;

            let mut hw_buf = vec![0u8; 1024];
            let mut hw_req = 0u32;
            if SetupDiGetDeviceRegistryPropertyW(
                h_dev_info,
                &dev_data,
                SPDRP_HARDWAREID,
                None,
                Some(&mut hw_buf),
                Some(&mut hw_req),
            )
            .is_err()
            {
                continue;
            }
            let u16_len = (hw_req as usize / 2).min(hw_buf.len() / 2);
            let words: Vec<u16> = hw_buf[..u16_len * 2]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            let hw_id = String::from_utf16_lossy(&words).to_ascii_uppercase();
            if !hw_id.contains("VEN_10DE") {
                continue;
            }

            let mut status = CM_DEVNODE_STATUS_FLAGS(0);
            let mut problem = CM_PROB(0);
            if CM_Get_DevNode_Status(&mut status, &mut problem, dev_data.DevInst, 0) == CR_SUCCESS {
                if (status & DN_HAS_PROBLEM).0 != 0 || (status & DN_STARTED).0 == 0 {
                    continue;
                }
            }

            let mut pwr_buf = [0u8; 128];
            let mut pwr_req = 0u32;
            let mut prop_type = DEVPROPTYPE(0);
            if SetupDiGetDevicePropertyW(
                h_dev_info,
                &dev_data,
                &power_data_key,
                &mut prop_type,
                Some(&mut pwr_buf),
                Some(&mut pwr_req),
                0,
            )
            .is_ok()
                && pwr_req >= 56
            {
                result = parse_cm_power_data(&pwr_buf[..pwr_req as usize]);
                break;
            }

            let mut reg_req = 0u32;
            if SetupDiGetDeviceRegistryPropertyW(
                h_dev_info,
                &dev_data,
                SPDRP_DEVICE_POWER_DATA,
                None,
                Some(&mut pwr_buf),
                Some(&mut reg_req),
            )
            .is_ok()
                && reg_req >= 56
            {
                result = parse_cm_power_data(&pwr_buf[..reg_req as usize]);
                break;
            }

            result = DgpuPowerState::Unknown;
            break;
        }

        let _ = SetupDiDestroyDeviceInfoList(h_dev_info);
        result
    }
}

pub fn read_nvidia_gpu_temp() -> Option<i32> {
    if NVML_SUSPENDED.load(std::sync::atomic::Ordering::SeqCst) {
        return None;
    }
    // Never wake a sleeping NVIDIA dGPU (D3cold) just to poll telemetry.
    if matches!(
        read_dgpu_power_state(),
        DgpuPowerState::Sleeping | DgpuPowerState::NotPresent
    ) {
        return None;
    }
    let mut st = NVML_STATE.lock().ok()?;
    if NVML_SUSPENDED.load(std::sync::atomic::Ordering::SeqCst) {
        return None;
    }
    if !st.loaded {
        if st
            .failed_at
            .is_some_and(|at| at.elapsed() < NVML_RETRY_BACKOFF)
        {
            return None;
        }
        let loaded = unsafe {
            let wname = to_wide("nvml.dll");
            LoadLibraryExW(PCWSTR(wname.as_ptr()), None, Default::default())
                .ok()
                .and_then(|hmod| {
                    let guard = LibGuard(hmod);
                    let init_ptr =
                        GetProcAddress(guard.as_raw(), windows::core::s!("nvmlInit_v2"))?;
                    let get_handle_ptr = GetProcAddress(
                        guard.as_raw(),
                        windows::core::s!("nvmlDeviceGetHandleByIndex_v2"),
                    )?;
                    let get_temp_ptr = GetProcAddress(
                        guard.as_raw(),
                        windows::core::s!("nvmlDeviceGetTemperature"),
                    )?;
                    let get_power_ptr = GetProcAddress(
                        guard.as_raw(),
                        windows::core::s!("nvmlDeviceGetPowerUsage"),
                    );
                    let get_clock_ptr =
                        GetProcAddress(guard.as_raw(), windows::core::s!("nvmlDeviceGetClockInfo"));
                    let get_util_ptr = GetProcAddress(
                        guard.as_raw(),
                        windows::core::s!("nvmlDeviceGetUtilizationRates"),
                    );
                    let get_mem_ptr = GetProcAddress(
                        guard.as_raw(),
                        windows::core::s!("nvmlDeviceGetMemoryInfo"),
                    );
                    let get_fields_ptr = GetProcAddress(
                        guard.as_raw(),
                        windows::core::s!("nvmlDeviceGetFieldValues"),
                    );
                    let shutdown_ptr =
                        GetProcAddress(guard.as_raw(), windows::core::s!("nvmlShutdown"));
                    let fns = NvmlFns {
                        init: std::mem::transmute(init_ptr),
                        shutdown: shutdown_ptr.map(|p| std::mem::transmute(p)),
                        get_handle: std::mem::transmute(get_handle_ptr),
                        get_temp: std::mem::transmute(get_temp_ptr),
                        get_power: get_power_ptr.map(|p| std::mem::transmute(p)),
                        get_clock: get_clock_ptr.map(|p| std::mem::transmute(p)),
                        get_util: get_util_ptr.map(|p| std::mem::transmute(p)),
                        get_mem: get_mem_ptr.map(|p| std::mem::transmute(p)),
                        get_field_values: get_fields_ptr.map(|p| std::mem::transmute(p)),
                    };
                    let raw_hmod = guard.0 .0 as usize;
                    std::mem::forget(guard); // Owned by NvmlSession; freed inside shutdown_nvml_locked(_, true).
                    Some((raw_hmod, fns))
                })
        };
        if let Some((raw_hmod, fns)) = loaded {
            st.hmod = raw_hmod;
            st.fns = Some(fns);
            st.loaded = true;
            st.failed_at = None;
        } else {
            st.failed_at = Some(std::time::Instant::now());
            return None;
        }
    }

    let fns = st.fns?;
    if !st.initialized || st.dev_ptr == 0 {
        if unsafe { (fns.init)() } != 0 {
            st.failed_at = Some(std::time::Instant::now());
            return None;
        }
        let mut dev = null_mut();
        if unsafe { (fns.get_handle)(0, &mut dev) } != 0 || dev.is_null() {
            if let Some(shutdown) = fns.shutdown {
                unsafe {
                    let _ = shutdown();
                }
            }
            st.failed_at = Some(std::time::Instant::now());
            return None;
        }
        st.initialized = true;
        st.dev_ptr = dev as usize;
        st.failed_at = None;
    }

    let mut temp = 0u32;
    let rc = unsafe { (fns.get_temp)(st.dev_ptr as *mut _, 0, &mut temp) };
    if rc == 0 && temp > 0 && temp < 150 {
        st.last_active_at = Some(std::time::Instant::now());
        Some(temp as i32)
    } else {
        // GPU may have been lost or unplugged; tear down handle cleanly
        shutdown_nvml_locked(&mut st, false);
        None
    }
}

pub fn read_nvidia_gpu_telemetry() -> NvidiaGpuTelemetry {
    let temp_c = read_nvidia_gpu_temp().map(|t| t.max(0) as u32);
    if temp_c.is_none() || NVML_SUSPENDED.load(std::sync::atomic::Ordering::SeqCst) {
        return NvidiaGpuTelemetry::default();
    }
    let Ok(st) = NVML_STATE.lock() else {
        return NvidiaGpuTelemetry {
            temp_c,
            ..Default::default()
        };
    };
    let (Some(fns), true) = (st.fns, st.initialized && st.dev_ptr != 0) else {
        return NvidiaGpuTelemetry {
            temp_c,
            ..Default::default()
        };
    };
    let dev = st.dev_ptr as *mut std::ffi::c_void;
    let power_w = fns.get_power.and_then(|f| {
        let mut mw = 0u32;
        let rc = unsafe { f(dev, &mut mw) };
        if rc == 0 && mw > 0 && mw <= 300_000 {
            Some((mw as f32) / 1000.0)
        } else {
            None
        }
    });
    let clock_mhz = fns.get_clock.and_then(|f| {
        let mut mhz = 0u32;
        // 0 = NVML_CLOCK_GRAPHICS
        let rc = unsafe { f(dev, 0, &mut mhz) };
        if rc == 0 && mhz > 0 && mhz < 5000 {
            Some(mhz)
        } else {
            None
        }
    });
    let mem_clock_mhz = fns.get_clock.and_then(|f| {
        let mut mhz = 0u32;
        // 2 = NVML_CLOCK_MEM; GDDR7 mobile clocks exceed 10,000 MHz (e.g., 11,401 MHz on RTX 5060).
        let rc = unsafe { f(dev, 2, &mut mhz) };
        if rc == 0 && mhz > 0 && mhz < 30000 {
            Some(mhz)
        } else {
            None
        }
    });
    let mem_temp_c = fns.get_field_values.and_then(|f| {
        let mut fv = NvmlFieldValue {
            field_id: NVML_FI_DEV_MEMORY_TEMP,
            ..Default::default()
        };
        let rc = unsafe { f(dev, 1, &mut fv) };
        if rc != 0 || fv.nvml_return != 0 {
            return None;
        }
        let val = match fv.value_type {
            NVML_VALUE_TYPE_UNSIGNED_INT | NVML_VALUE_TYPE_UNSIGNED_LONG => {
                u32::from_le_bytes([fv.value[0], fv.value[1], fv.value[2], fv.value[3]])
            }
            NVML_VALUE_TYPE_UNSIGNED_LONG_LONG => {
                u64::from_le_bytes(fv.value).min(u32::MAX as u64) as u32
            }
            NVML_VALUE_TYPE_SIGNED_INT => {
                let s = i32::from_le_bytes([fv.value[0], fv.value[1], fv.value[2], fv.value[3]]);
                if s <= 0 {
                    return None;
                }
                s as u32
            }
            NVML_VALUE_TYPE_SIGNED_LONG_LONG => {
                let s = i64::from_le_bytes(fv.value);
                if s <= 0 {
                    return None;
                }
                s.min(u32::MAX as i64) as u32
            }
            _ => return None,
        };
        (val > 0 && val < 150).then_some(val)
    });
    let util_pct = fns.get_util.and_then(|f| {
        let mut util = NvmlUtilization::default();
        let rc = unsafe { f(dev, &mut util) };
        if rc == 0 && util.gpu <= 100 {
            Some(util.gpu as u8)
        } else {
            None
        }
    });
    let (mem_used_mb, mem_total_mb) = fns
        .get_mem
        .and_then(|f| {
            let mut mem = NvmlMemory::default();
            let rc = unsafe { f(dev, &mut mem) };
            if rc == 0 && mem.total > 0 {
                let used = (mem.used / (1024 * 1024)) as u32;
                let total = (mem.total / (1024 * 1024)) as u32;
                Some((Some(used), Some(total)))
            } else {
                None
            }
        })
        .unwrap_or((None, None));
    NvidiaGpuTelemetry {
        temp_c,
        mem_temp_c,
        util_pct,
        power_w,
        clock_mhz,
        mem_clock_mhz,
        mem_used_mb,
        mem_total_mb,
    }
}

pub struct BuiltInDisplay {
    pub gdi_name: String,
    pub adapter_luid: LUID,
    pub target_id: u32,
}

pub fn find_builtin_display() -> Option<BuiltInDisplay> {
    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    if unsafe {
        GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
    }
    .0 != 0
    {
        return None;
    }
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
    if unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        )
    }
    .0 != 0
    {
        return None;
    }
    let active_paths: Vec<_> = paths.into_iter().take(path_count as usize).collect();
    let mut fallback: Option<BuiltInDisplay> = None;
    let resolve_source = |path: &DISPLAYCONFIG_PATH_INFO| -> Option<BuiltInDisplay> {
        let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            },
            ..Default::default()
        };
        if unsafe { DisplayConfigGetDeviceInfo(&mut source.header) } == 0 {
            let gdi = String::from_utf16_lossy(
                source
                    .viewGdiDeviceName
                    .split(|&c| c == 0)
                    .next()
                    .unwrap_or(&[]),
            );
            Some(BuiltInDisplay {
                gdi_name: gdi,
                adapter_luid: path.targetInfo.adapterId,
                target_id: path.targetInfo.id,
            })
        } else {
            None
        }
    };
    for path in &active_paths {
        let mut target = DISPLAYCONFIG_TARGET_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                size: std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                adapterId: path.targetInfo.adapterId,
                id: path.targetInfo.id,
            },
            ..Default::default()
        };
        if unsafe { DisplayConfigGetDeviceInfo(&mut target.header) } != 0 {
            continue;
        }
        // 6 = DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS
        let is_internal = target.outputTechnology == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL
            || target.outputTechnology == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED
            || target.outputTechnology.0 == 6;
        if is_internal {
            if let Some(d) = resolve_source(path) {
                return Some(d);
            }
        } else if fallback.is_none() && active_paths.len() == 1 {
            // In Discrete GPU (MUX) mode, some NVIDIA drivers report the sole built-in eDP panel
            // as external DisplayPort — fall back safely when only 1 display is active.
            fallback = resolve_source(path);
        }
    }
    fallback
}

pub fn display_rates() -> (Option<u32>, Vec<u32>) {
    let Some(panel) = find_builtin_display() else {
        return (None, Vec::new());
    };
    let wgdi = to_wide(&panel.gdi_name);
    let mut cur_mode = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    let current = if unsafe {
        EnumDisplaySettingsW(PCWSTR(wgdi.as_ptr()), ENUM_CURRENT_SETTINGS, &mut cur_mode)
    }
    .as_bool()
    {
        Some(cur_mode.dmDisplayFrequency)
    } else {
        None
    };

    let mut available = Vec::new();
    let mut idx = 0u32;
    let cur_w = cur_mode.dmPelsWidth;
    let cur_h = cur_mode.dmPelsHeight;
    loop {
        let mut mode = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        if !unsafe {
            EnumDisplaySettingsW(
                PCWSTR(wgdi.as_ptr()),
                windows::Win32::Graphics::Gdi::ENUM_DISPLAY_SETTINGS_MODE(idx),
                &mut mode,
            )
        }
        .as_bool()
        {
            break;
        }
        let same_res =
            cur_w == 0 || cur_h == 0 || (mode.dmPelsWidth == cur_w && mode.dmPelsHeight == cur_h);
        if same_res
            && mode.dmDisplayFrequency >= 40
            && !available.contains(&mode.dmDisplayFrequency)
        {
            available.push(mode.dmDisplayFrequency);
        }
        idx += 1;
    }
    if available.is_empty() {
        if let Some(c) = current {
            available.push(c);
        }
    }
    available.sort_unstable_by(|a, b| b.cmp(a));
    (current, available)
}

fn set_display_refresh_rate_with_flags(hz: u32, persist_registry: bool) -> Result<(), String> {
    let panel = find_builtin_display().ok_or_else(|| "Built-in display not found".to_string())?;
    let wgdi = to_wide(&panel.gdi_name);
    let mut mode = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    if !unsafe { EnumDisplaySettingsW(PCWSTR(wgdi.as_ptr()), ENUM_CURRENT_SETTINGS, &mut mode) }
        .as_bool()
    {
        return Err("Failed to query current display settings".into());
    }
    if mode.dmDisplayFrequency == hz {
        return Ok(());
    }
    mode.dmDisplayFrequency = hz;
    let mut fields = DM_DISPLAYFREQUENCY;
    if mode.dmPelsWidth > 0 && mode.dmPelsHeight > 0 {
        fields |= DM_PELSWIDTH | DM_PELSHEIGHT;
    }
    if mode.dmBitsPerPel > 0 {
        fields |= DM_BITSPERPEL;
    }
    mode.dmFields = fields;
    let flags = if persist_registry {
        CDS_UPDATEREGISTRY
    } else {
        CDS_TYPE(0)
    };
    let res = unsafe {
        ChangeDisplaySettingsExW(
            PCWSTR(wgdi.as_ptr()),
            Some(&mode),
            HWND::default(),
            flags,
            None,
        )
    };
    if res.0 != 0 {
        return Err(format!(
            "ChangeDisplaySettingsExW refused rate {hz} Hz (code {})",
            res.0
        ));
    }
    Ok(())
}

pub fn set_display_refresh_rate(hz: u32) -> Result<(), String> {
    set_display_refresh_rate_with_flags(hz, true)
}

/// Switches refresh rate temporarily without writing `CDS_UPDATEREGISTRY`.
pub fn set_display_refresh_rate_ephemeral(hz: u32) -> Result<(), String> {
    set_display_refresh_rate_with_flags(hz, false)
}

pub fn is_hdr_active() -> bool {
    let Some(panel) = find_builtin_display() else {
        return false;
    };
    #[repr(C)]
    struct AdvancedColorInfo {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
        flags: u32,
        color_encoding: u32,
        bits_per_color_channel: u32,
    }
    let mut info = AdvancedColorInfo {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
            size: std::mem::size_of::<AdvancedColorInfo>() as u32,
            adapterId: panel.adapter_luid,
            id: panel.target_id,
        },
        flags: 0,
        color_encoding: 0,
        bits_per_color_channel: 0,
    };
    unsafe { DisplayConfigGetDeviceInfo(&mut info.header) == 0 && (info.flags & 0b110) == 0b010 }
}

// ---- Windows Power Overlay & Scheme Management (PowrProf) ----

pub const BALANCED_SCHEME_GUID: &str = "381b4222-f694-41f0-9685-ff5bb260df2e";
const GUID_EFFICIENCY: GUID = GUID::from_u128(0x961cc777_2547_4f9d_8174_7d86181b8a7a);
const GUID_BALANCED_PLAN: GUID = GUID::from_u128(0x381b4222_f694_41f0_9685_ff5bb260df2e);
const GUID_PERFORMANCE: GUID = GUID::from_u128(0xded574b5_45a0_4f42_8737_46345c09c238);

pub fn format_guid(g: &GUID) -> String {
    format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        g.data1,
        g.data2,
        g.data3,
        g.data4[0],
        g.data4[1],
        g.data4[2],
        g.data4[3],
        g.data4[4],
        g.data4[5],
        g.data4[6],
        g.data4[7],
    )
}

pub fn parse_guid(raw: &str) -> Option<GUID> {
    let hex: String = raw
        .trim()
        .trim_matches(|c| c == '{' || c == '}')
        .chars()
        .filter(|c| *c != '-')
        .collect();
    if hex.len() != 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let d1 = u32::from_str_radix(&hex[0..8], 16).ok()?;
    let d2 = u16::from_str_radix(&hex[8..12], 16).ok()?;
    let d3 = u16::from_str_radix(&hex[12..16], 16).ok()?;
    let mut d4 = [0u8; 8];
    for i in 0..8 {
        d4[i] = u8::from_str_radix(&hex[16 + i * 2..18 + i * 2], 16).ok()?;
    }
    Some(GUID::from_values(d1, d2, d3, d4))
}

pub fn get_active_power_scheme_guid() -> Option<String> {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::System::Power::PowerGetActiveScheme;
    unsafe {
        let mut ptr: *mut GUID = null_mut();
        if PowerGetActiveScheme(None, &mut ptr).is_err() || ptr.is_null() {
            return None;
        }
        let s = format_guid(&*ptr);
        let _ = LocalFree(HLOCAL(ptr as *mut _));
        Some(s)
    }
}

pub fn is_balanced_scheme_active() -> bool {
    get_active_power_scheme_guid()
        .as_deref()
        .is_some_and(|g| g.eq_ignore_ascii_case(BALANCED_SCHEME_GUID))
}

pub fn get_power_overlay_mode() -> Option<&'static str> {
    type FnGetOverlay = unsafe extern "system" fn(*mut GUID) -> u32;
    let wlib = to_wide("powrprof.dll");
    let lib = LibGuard(
        unsafe { LoadLibraryExW(PCWSTR(wlib.as_ptr()), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
            .ok()?,
    );
    let ptr = unsafe {
        GetProcAddress(
            lib.as_raw(),
            windows::core::s!("PowerGetEffectiveOverlayScheme"),
        )
    }?;
    let func: FnGetOverlay = unsafe { std::mem::transmute(ptr) };
    let mut guid = GUID::zeroed();
    if unsafe { func(&mut guid) } != 0 {
        return None;
    }
    if guid == GUID_EFFICIENCY {
        Some("Efficiency")
    } else if guid == GUID::zeroed() || guid == GUID_BALANCED_PLAN {
        Some("Balanced")
    } else if guid == GUID_PERFORMANCE {
        Some("Performance")
    } else {
        None
    }
}

pub fn set_power_overlay_mode(mode: &str) -> Result<(), String> {
    use windows::Win32::System::Power::PowerSetActiveScheme;
    type FnSetOverlay = unsafe extern "system" fn(*const GUID) -> u32;
    let wlib = to_wide("powrprof.dll");
    let lib = LibGuard(
        unsafe { LoadLibraryExW(PCWSTR(wlib.as_ptr()), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
            .map_err(|e| format!("powrprof.dll load failed: {e}"))?,
    );
    let ptr = unsafe {
        GetProcAddress(
            lib.as_raw(),
            windows::core::s!("PowerSetActiveOverlayScheme"),
        )
    }
    .ok_or_else(|| "PowerSetActiveOverlayScheme not found".to_string())?;
    let func: FnSetOverlay = unsafe { std::mem::transmute(ptr) };
    // Windows 11 power overlays (Efficiency / Balanced / Performance) only take effect when
    // the base power plan is the standard Balanced plan; OEM plans like "HONOR Performance"
    // cause PowerSetActiveOverlayScheme to be ignored. Switch base plan to Balanced first.
    if !is_balanced_scheme_active() {
        let _ = unsafe { PowerSetActiveScheme(None, Some(&GUID_BALANCED_PLAN)) };
    }
    let guid = match mode.to_ascii_lowercase().as_str() {
        "efficiency" => GUID_EFFICIENCY,
        "performance" => GUID_PERFORMANCE,
        _ => GUID::zeroed(),
    };
    let rc = unsafe { func(&guid) };
    if rc != 0 {
        return Err(format!("PowerSetActiveOverlayScheme failed (code {rc})"));
    }
    Ok(())
}

#[allow(dead_code)]
pub fn read_power_scheme_name(guid_str: &str) -> Option<String> {
    use windows::Win32::System::Power::PowerReadFriendlyName;

    let g = parse_guid(guid_str)?;
    let mut buf = [0u16; 256];
    let mut buf_sz = (buf.len() * 2) as u32;
    let rc = unsafe {
        PowerReadFriendlyName(
            None,
            Some(&g),
            None,
            None,
            Some(buf.as_mut_ptr() as *mut u8),
            &mut buf_sz,
        )
    };
    if rc.0 == 0 && buf_sz >= 2 {
        let len = ((buf_sz as usize) / 2).min(buf.len());
        let name = String::from_utf16_lossy(&buf[..len])
            .trim_end_matches('\0')
            .trim()
            .to_string();
        if name.is_empty() {
            Some("Power Plan".into())
        } else {
            Some(name)
        }
    } else {
        None
    }
}

#[allow(dead_code)]
pub fn power_scheme_exists(guid_str: &str) -> bool {
    read_power_scheme_name(guid_str).is_some()
}

// ---- Compatibility wrappers & additional Win32 helpers ----

pub type HidDevice = HidDeviceInfo;
pub type PowerState = SystemBatteryStatus;

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayInfo {
    pub gdi_name: String,
    pub current_hz: Option<u32>,
    pub highest_hz: u32,
    pub available_hz: Vec<u32>,
}

pub struct SingleInstanceGuard(HANDLE);

unsafe impl Send for SingleInstanceGuard {}
unsafe impl Sync for SingleInstanceGuard {}

impl SingleInstanceGuard {
    pub fn acquire(name: &str) -> Option<Self> {
        use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
        use windows::Win32::System::Threading::CreateMutexW;
        let wname = to_wide(name);
        let handle = unsafe { CreateMutexW(None, true, PCWSTR(wname.as_ptr())) }.ok()?;
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return None;
        }
        Some(Self(handle))
    }
}

pub fn signal_existing_instance(event_name: &str) {
    use windows::Win32::System::Threading::{OpenEventW, SetEvent, EVENT_MODIFY_STATE};
    let wname = to_wide(event_name);
    if let Ok(h) = unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(wname.as_ptr())) } {
        unsafe {
            let _ = SetEvent(h);
            let _ = CloseHandle(h);
        }
    }
}

pub fn is_single_instance_running(mutex_name: &str) -> bool {
    use windows::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED};
    use windows::Win32::System::Threading::{OpenMutexW, SYNCHRONIZATION_ACCESS_RIGHTS};

    let wname = to_wide(mutex_name);
    match unsafe {
        OpenMutexW(
            SYNCHRONIZATION_ACCESS_RIGHTS(0x0010_0000),
            false,
            PCWSTR(wname.as_ptr()),
        )
    } {
        Ok(h) => {
            unsafe {
                let _ = CloseHandle(h);
            }
            true
        }
        Err(e) => e.code() == ERROR_ACCESS_DENIED.into(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SingleInstanceStatus {
    Acquired,
    AlreadyRunning,
    Error,
}

pub fn acquire_single_instance_status(mutex_name: &str) -> SingleInstanceStatus {
    use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::CreateMutexW;

    let wname = to_wide(mutex_name);
    let Ok(h) = (unsafe { CreateMutexW(None, false, PCWSTR(wname.as_ptr())) }) else {
        return SingleInstanceStatus::Error;
    };
    let already = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    if already {
        unsafe {
            let _ = CloseHandle(h);
        }
        SingleInstanceStatus::AlreadyRunning
    } else {
        // Intentionally keep mutex handle alive for the lifetime of the process
        let _ = h;
        SingleInstanceStatus::Acquired
    }
}

pub fn acquire_single_instance(mutex_name: &str) -> bool {
    matches!(
        acquire_single_instance_status(mutex_name),
        SingleInstanceStatus::Acquired
    )
}

/// Quotes a single CLI argument using Windows `CommandLineToArgvW` / MSVC CRT rules.
pub fn quote_win_arg(arg: &str) -> String {
    if !arg.is_empty()
        && !arg
            .chars()
            .any(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '"'))
    {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Resolves `<SystemRoot>\System32\<exe>`, falling back to `C:\Windows\System32\<exe>`.
pub fn system32_exe(exe: &str) -> std::path::PathBuf {
    let root = std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("WINDIR"))
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"));
    root.join("System32").join(exe)
}

/// Resolves `<SystemRoot>\System32\WindowsPowerShell\v1.0\powershell.exe`.
pub fn system32_powershell() -> std::path::PathBuf {
    system32_exe("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe")
}

/// Joins CLI arguments with exact Windows command-line escaping.
pub fn join_win_args<S: AsRef<str>>(args: &[S]) -> String {
    let mut out = String::new();
    for (idx, a) in args.iter().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        out.push_str(&quote_win_arg(a.as_ref()));
    }
    out
}

/// Spawns a named background thread without panicking/aborting on OS thread creation failure.
pub fn spawn_bg<F>(name: &str, f: F) -> bool
where
    F: FnOnce() + Send + 'static,
{
    match std::thread::Builder::new().name(name.into()).spawn(f) {
        Ok(_) => true,
        Err(e) => {
            crate::maintenance::logger::warn(&format!("Failed to spawn thread {name}: {e}"));
            false
        }
    }
}

pub fn signal_show_event(event_name: &str) -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenEventW, SetEvent, EVENT_MODIFY_STATE};

    let wname = to_wide(event_name);
    if let Ok(h) = unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(wname.as_ptr())) } {
        let ok = unsafe { SetEvent(h) }.is_ok();
        unsafe {
            let _ = CloseHandle(h);
        }
        return ok;
    }
    false
}

pub struct NamedEventGroup {
    stop_event: isize,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl NamedEventGroup {
    pub fn stop(&mut self) {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::SetEvent;

        if self.stop_event != 0 {
            unsafe {
                let _ = SetEvent(HANDLE(self.stop_event as *mut _));
            }
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        if self.stop_event != 0 {
            let raw = std::mem::replace(&mut self.stop_event, 0);
            unsafe {
                let _ = CloseHandle(HANDLE(raw as *mut _));
            }
        }
    }
}

impl Drop for NamedEventGroup {
    fn drop(&mut self) {
        self.stop();
    }
}

struct OwnedHandlesGuard(Vec<isize>);

impl Drop for OwnedHandlesGuard {
    fn drop(&mut self) {
        use windows::Win32::Foundation::CloseHandle;
        for raw in self.0.drain(..) {
            if raw != 0 {
                unsafe {
                    let _ = CloseHandle(HANDLE(raw as *mut _));
                }
            }
        }
    }
}

pub(crate) const TRAY_INSTANCE_MUTEX: &str = "Local\\MagicDeckSingleInstance";
pub(crate) const TRAY_RESTART_EVENT: &str = "Local\\MagicDeckRestartTrayV1";
pub(crate) use tray_restart::{
    TrayRestartAttempt, TrayRestartLaunchError, TrayRestartOutcome, TrayRestartReady,
    TrayRestartRequest,
};

mod tray_restart {
    use std::io;
    use std::mem::size_of;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::process::{Child, Command};
    use std::ptr::null;
    use windows_sys::core::{w, PCWSTR};
    use windows_sys::Win32::Foundation::{
        GetLastError, ERROR_ALREADY_EXISTS, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
        WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_READ,
        FILE_MAP_WRITE, PAGE_READWRITE,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, OpenEventW, OpenProcess, SetEvent, WaitForMultipleObjects,
        EVENT_MODIFY_STATE, INFINITE,
    };

    const SLOT: PCWSTR = w!("Local\\MagicDeckTrayRestartRequestV1");
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const ID_SIZE: usize = size_of::<u128>();

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum TrayRestartAttempt {
        Replace,
        Start,
        Recover,
    }

    impl TrayRestartAttempt {
        pub(crate) fn parse(value: &str) -> Option<Self> {
            match value {
                "replace" => Some(Self::Replace),
                "start" => Some(Self::Start),
                "recover" => Some(Self::Recover),
                _ => None,
            }
        }

        fn arg(self) -> &'static str {
            match self {
                Self::Replace => "replace",
                Self::Start => "start",
                Self::Recover => "recover",
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum TrayRestartOutcome {
        Replaced,
        Started,
        Recovered,
        Pending,
    }

    pub(crate) enum TrayRestartLaunchError {
        Failed(io::Error),
        Unconfirmed(io::Error),
    }

    pub(crate) struct TrayRestartReady(OwnedHandle);

    impl TrayRestartReady {
        pub(crate) fn signal(self) -> io::Result<()> {
            signal(&self.0)
        }
    }

    /// The exclusive mapping carries only the request ID. Its lifetime covers the UI
    /// observer and the supervisor so a second request cannot race the same shutdown.
    pub(crate) struct TrayRestartRequest {
        _slot: OwnedHandle,
        id: u128,
        armed: OwnedHandle,
        commit: OwnedHandle,
        primary_ready: OwnedHandle,
        recovery_ready: OwnedHandle,
        replaced: OwnedHandle,
        recovered: OwnedHandle,
        failed: OwnedHandle,
    }

    impl TrayRestartRequest {
        pub(crate) fn create() -> Result<Self, String> {
            let raw = unsafe {
                CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    null(),
                    PAGE_READWRITE,
                    0,
                    ID_SIZE as u32,
                    SLOT,
                )
            };
            let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
            let slot = owned(raw).map_err(|e| format!("无法创建托盘交接请求：{e}"))?;
            if already_exists {
                return Err("已有托盘交接正在进行，请稍后重试".into());
            }
            let id = unsafe { windows::Win32::System::Com::CoCreateGuid() }
                .map_err(|e| format!("无法生成托盘交接请求标识：{e}"))?
                .to_u128();
            let request =
                Self::events(slot, id, true).map_err(|e| format!("无法创建托盘交接事件：{e}"))?;
            let view = unsafe {
                MapViewOfFile(request._slot.as_raw_handle(), FILE_MAP_WRITE, 0, 0, ID_SIZE)
            };
            if view.Value.is_null() {
                return Err(format!(
                    "无法写入托盘交接请求：{}",
                    io::Error::last_os_error()
                ));
            }
            unsafe {
                view.Value.cast::<u128>().write_volatile(id);
                UnmapViewOfFile(view);
            }
            Ok(request)
        }

        pub(crate) fn open(expected_id: Option<&str>) -> io::Result<Self> {
            let slot = owned(unsafe { OpenFileMappingW(FILE_MAP_READ, 0, SLOT) })?;
            let view = unsafe { MapViewOfFile(slot.as_raw_handle(), FILE_MAP_READ, 0, 0, ID_SIZE) };
            if view.Value.is_null() {
                return Err(io::Error::last_os_error());
            }
            let id = unsafe {
                let id = view.Value.cast::<u128>().read_volatile();
                UnmapViewOfFile(view);
                id
            };
            if id == 0
                || expected_id
                    .is_some_and(|expected| u128::from_str_radix(expected, 16).ok() != Some(id))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Tray restart request ID mismatch",
                ));
            }
            Self::events(slot, id, false)
        }

        fn events(slot: OwnedHandle, id: u128, create: bool) -> io::Result<Self> {
            let event = |suffix| {
                let name =
                    super::to_wide(&format!("Local\\MagicDeckTrayRestartV1-{id:032x}-{suffix}"));
                if create {
                    let raw = unsafe { CreateEventW(null(), 1, 0, name.as_ptr()) };
                    let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
                    let handle = owned(raw)?;
                    if already_exists {
                        return Err(io::Error::from_raw_os_error(ERROR_ALREADY_EXISTS as i32));
                    }
                    Ok(handle)
                } else {
                    owned(unsafe { OpenEventW(SYNCHRONIZE | EVENT_MODIFY_STATE, 0, name.as_ptr()) })
                }
            };
            Ok(Self {
                _slot: slot,
                id,
                armed: event("armed")?,
                commit: event("commit")?,
                primary_ready: event("primary-ready")?,
                recovery_ready: event("recovery-ready")?,
                replaced: event("replaced")?,
                recovered: event("recovered")?,
                failed: event("failed")?,
            })
        }

        pub(crate) fn start_supervisor(&self, predecessor: Option<u32>) -> io::Result<Child> {
            Command::new(std::env::current_exe()?)
                .arg("--tray-restart-supervisor")
                .arg(format!("{:032x}", self.id))
                .arg(predecessor.unwrap_or(0).to_string())
                .spawn()
        }

        pub(crate) fn hand_off(&self) -> io::Result<()> {
            let mut supervisor = self.start_supervisor(Some(std::process::id()))?;
            wait_for_child_signal(&mut supervisor, &self.armed, 3_500)?;
            signal(&self.commit)
        }

        pub(crate) fn wait_for_predecessor(&self, pid: u32) -> io::Result<()> {
            let predecessor = owned(unsafe { OpenProcess(SYNCHRONIZE, 0, pid) })?;
            signal(&self.armed)?;
            let decision = wait(
                &[
                    self.failed.as_raw_handle(),
                    self.commit.as_raw_handle(),
                    predecessor.as_raw_handle(),
                ],
                INFINITE,
            )?;
            if decision != Some(1) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "Tray handoff was cancelled",
                ));
            }
            // The old process may be in hardware cleanup for an arbitrary duration.
            // Only its actual exit allows a replacement to attempt the tray mutex.
            wait(&[predecessor.as_raw_handle()], INFINITE)?;
            Ok(())
        }

        pub(crate) fn launch_and_wait(
            &self,
            attempt: TrayRestartAttempt,
        ) -> Result<(), TrayRestartLaunchError> {
            let exe = std::env::current_exe().map_err(TrayRestartLaunchError::Failed)?;
            let mut child = Command::new(exe)
                .arg("--tray-restart")
                .arg(format!("{:032x}", self.id))
                .arg(attempt.arg())
                .spawn()
                .map_err(TrayRestartLaunchError::Failed)?;
            let ready = match attempt {
                TrayRestartAttempt::Recover => &self.recovery_ready,
                _ => &self.primary_ready,
            };
            wait_for_child_signal(&mut child, ready, INFINITE).map_err(|e| {
                // A clean exit before readiness is a quit request. Recovery is
                // safe only after confirmed startup failure and process exit.
                if matches!(child.try_wait(), Ok(Some(status)) if !status.success()) {
                    TrayRestartLaunchError::Failed(e)
                } else {
                    TrayRestartLaunchError::Unconfirmed(e)
                }
            })
        }

        pub(crate) fn into_ready(self, attempt: TrayRestartAttempt) -> TrayRestartReady {
            TrayRestartReady(match attempt {
                TrayRestartAttempt::Recover => self.recovery_ready,
                _ => self.primary_ready,
            })
        }

        pub(crate) fn report(&self, result: Option<TrayRestartAttempt>) -> io::Result<()> {
            signal(match result {
                Some(TrayRestartAttempt::Recover) => &self.recovered,
                Some(_) => &self.replaced,
                None => &self.failed,
            })
        }

        pub(crate) fn wait_for_outcome(
            &self,
            supervisor: Option<&Child>,
        ) -> Result<TrayRestartOutcome, String> {
            let mut handles = vec![
                self.failed.as_raw_handle(),
                self.recovered.as_raw_handle(),
                self.replaced.as_raw_handle(),
            ];
            if let Some(child) = supervisor {
                handles.push(child.as_raw_handle());
            }
            match wait(&handles, 30_000).map_err(|e| format!("无法确认托盘交接结果：{e}"))?
            {
                Some(0) => Err("托盘交接失败，请重试".into()),
                Some(1) => Ok(TrayRestartOutcome::Recovered),
                Some(2) if supervisor.is_some() => Ok(TrayRestartOutcome::Started),
                Some(2) => Ok(TrayRestartOutcome::Replaced),
                Some(_) => Err("托盘交接进程提前退出，请重试".into()),
                None => Ok(TrayRestartOutcome::Pending),
            }
        }
    }

    fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
        if handle.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
        }
    }

    fn signal(event: &OwnedHandle) -> io::Result<()> {
        if unsafe { SetEvent(event.as_raw_handle()) } != 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn wait(handles: &[HANDLE], timeout_ms: u32) -> io::Result<Option<usize>> {
        let count = handles.len() as u32;
        let result = unsafe { WaitForMultipleObjects(count, handles.as_ptr(), 0, timeout_ms) };
        match result {
            WAIT_TIMEOUT => Ok(None),
            n if (WAIT_OBJECT_0..WAIT_OBJECT_0 + count).contains(&n) => {
                Ok(Some((n - WAIT_OBJECT_0) as usize))
            }
            _ => Err(io::Error::last_os_error()),
        }
    }

    fn wait_for_child_signal(
        child: &mut Child,
        event: &OwnedHandle,
        timeout_ms: u32,
    ) -> io::Result<()> {
        match wait(&[child.as_raw_handle(), event.as_raw_handle()], timeout_ms)? {
            Some(1) if child.try_wait()?.is_none() => Ok(()),
            Some(_) => Err(io::Error::other(format!(
                "Tray child exited before handoff was confirmed: {:?}",
                child.try_wait()?
            ))),
            None => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Tray child did not acknowledge handoff",
            )),
        }
    }
}

/// Waits on multiple named auto-reset events using a single `WaitForMultipleObjects` thread.
/// Closing/dropping the returned `NamedEventGroup` signals the internal stop event, joins the
/// waiter thread, and closes all event handles.
pub fn wait_for_named_events(
    events: Vec<(&'static str, Box<dyn Fn() + Send + 'static>)>,
) -> Option<NamedEventGroup> {
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{CreateEventW, WaitForMultipleObjects, INFINITE};

    const MAX_NAMED_WAIT_EVENTS: usize = 63; // MAXIMUM_WAIT_OBJECTS (64) minus stop event
    if events.is_empty() || events.len() > MAX_NAMED_WAIT_EVENTS {
        return None;
    }

    let stop = unsafe { CreateEventW(None, true, false, None) }.ok()?;
    let stop_raw = stop.0 as isize;
    let mut named_raws = Vec::with_capacity(events.len());
    let mut callbacks = Vec::with_capacity(events.len());

    for (name, cb) in events {
        let wname = to_wide(name);
        if let Ok(h) = unsafe { CreateEventW(None, false, false, PCWSTR(wname.as_ptr())) } {
            named_raws.push(h.0 as isize);
            callbacks.push(cb);
        }
    }

    if named_raws.is_empty() {
        unsafe {
            let _ = CloseHandle(stop);
        }
        return None;
    }

    let owned = OwnedHandlesGuard(named_raws);
    let thread = std::thread::Builder::new()
        .name("md-ipc-wait".into())
        .spawn(move || {
            let owned = owned;
            let mut wait_handles = Vec::with_capacity(1 + owned.0.len());
            wait_handles.push(HANDLE(stop_raw as *mut _));
            for raw in &owned.0 {
                wait_handles.push(HANDLE(*raw as *mut _));
            }
            loop {
                let res = unsafe { WaitForMultipleObjects(&wait_handles, false, INFINITE) };
                let base = WAIT_OBJECT_0.0;
                if res.0 == base {
                    break;
                }
                if res.0 > base && res.0 <= base + callbacks.len() as u32 {
                    let idx = (res.0 - base - 1) as usize;
                    callbacks[idx]();
                } else {
                    break;
                }
            }
        })
        .ok();

    let Some(thread) = thread else {
        unsafe {
            let _ = CloseHandle(stop);
        }
        return None;
    };

    Some(NamedEventGroup {
        stop_event: stop_raw,
        thread: Some(thread),
    })
}

pub fn is_russian_ui() -> bool {
    use windows::Win32::Globalization::GetUserDefaultUILanguage;
    let lang = unsafe { GetUserDefaultUILanguage() };
    (lang & 0x3FF) == 0x19 // LANG_RUSSIAN
}

pub fn is_chinese_ui() -> bool {
    use windows::Win32::Globalization::GetUserDefaultUILanguage;
    let lang = unsafe { GetUserDefaultUILanguage() };
    (lang & 0x3FF) == 0x04 // LANG_CHINESE
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

pub fn get_power_state() -> PowerState {
    system_power_status()
}

pub fn get_built_in_display_info() -> Option<DisplayInfo> {
    let panel = find_builtin_display()?;
    let (current_hz, available_hz) = display_rates();
    let highest_hz = available_hz.iter().copied().max().unwrap_or(0);
    Some(DisplayInfo {
        gdi_name: panel.gdi_name,
        current_hz,
        highest_hz,
        available_hz,
    })
}

pub fn set_built_in_refresh_rate(hz: u32) -> Result<(), String> {
    set_display_refresh_rate(hz)
}

pub fn set_built_in_refresh_rate_ephemeral(hz: u32) -> Result<(), String> {
    set_display_refresh_rate_ephemeral(hz)
}

pub fn apps_use_light_theme() -> bool {
    !is_system_dark_mode()
}

pub fn apply_dwm_window_theme(hwnd: isize, dark: bool, backdrop: &str) {
    apply_dwm_backdrop(hwnd, dark, backdrop);
}

pub fn list_hid_devices() -> Vec<HidDevice> {
    list_present_hid()
}

pub fn write_hid_report(path: &str, report: &[u8]) -> Result<(), String> {
    write_hid_output_report(path, report)
}

pub fn open_shell_target(target: &str) -> Result<(), String> {
    open_target_via_shell(target)
}

pub fn set_execution_state(active: bool, keep_screen: bool) {
    set_keep_awake_state(active, keep_screen);
}

pub fn tap_key(vk: u16) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY,
    };
    let inputs = [
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk),
                    ..Default::default()
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk),
                    dwFlags: KEYEVENTF_KEYUP,
                    ..Default::default()
                },
            },
        },
    ];
    unsafe {
        let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

pub fn turn_monitor_off() {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        SendMessageW, HWND_BROADCAST, SC_MONITORPOWER, WM_SYSCOMMAND,
    };
    unsafe {
        let _ = SendMessageW(
            HWND_BROADCAST,
            WM_SYSCOMMAND,
            WPARAM(SC_MONITORPOWER as usize),
            LPARAM(2),
        );
    }
}

fn with_default_mic_volume<T, F>(f: F) -> Result<T, String>
where
    F: FnOnce(&windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume) -> Result<T, String>,
{
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    use windows::Win32::Media::Audio::{
        eCapture, eConsole, IMMDeviceEnumerator, MMDeviceEnumerator,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
    };

    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let should_uninit = hr.is_ok();

    let res = (|| -> Result<T, String> {
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                .map_err(|e| format!("MMDeviceEnumerator failed: {e}"))?;
        let device = unsafe { enumerator.GetDefaultAudioEndpoint(eCapture, eConsole) }
            .map_err(|e| format!("No default capture device: {e}"))?;
        let vol: IAudioEndpointVolume = unsafe { device.Activate(CLSCTX_ALL, None) }
            .map_err(|e| format!("IAudioEndpointVolume activate failed: {e}"))?;
        f(&vol)
    })();

    if should_uninit {
        unsafe { CoUninitialize() };
    }
    res
}

pub fn is_default_mic_muted() -> Option<bool> {
    with_default_mic_volume(|vol| {
        let muted = unsafe { vol.GetMute() }
            .map_err(|e| format!("GetMute failed: {e}"))?
            .as_bool();
        Ok(muted)
    })
    .ok()
}

pub fn set_default_mic_muted(muted: bool) -> Result<bool, String> {
    with_default_mic_volume(|vol| {
        unsafe { vol.SetMute(muted, null_mut()) }.map_err(|e| format!("SetMute failed: {e}"))?;
        Ok(muted)
    })
}

pub fn toggle_default_mic_mute() -> Result<bool, String> {
    with_default_mic_volume(|vol| {
        let current = unsafe { vol.GetMute() }
            .map_err(|e| format!("GetMute failed: {e}"))?
            .as_bool();
        let next = !current;
        unsafe { vol.SetMute(next, null_mut()) }.map_err(|e| format!("SetMute failed: {e}"))?;
        Ok(next)
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElevatedRunOutcome {
    Exited(u32),
    UnconfirmedNoHandle,
}

pub fn run_elevated_self_checked(args: &str) -> Result<ElevatedRunOutcome, String> {
    use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
    use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};

    let exe = std::env::current_exe().map_err(|e| format!("Executable path unknown: {e}"))?;
    let exe_str = exe.to_string_lossy();
    let verb = to_wide("runas");
    let file = to_wide(&exe_str);
    let params = to_wide(args);

    let mut sei = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };

    unsafe { ShellExecuteExW(&mut sei) }
        .map_err(|_| "UAC prompt was cancelled or failed to start".to_string())?;

    if sei.hProcess.is_invalid() || sei.hProcess.0.is_null() {
        return Ok(ElevatedRunOutcome::UnconfirmedNoHandle);
    }

    unsafe {
        let _ = WaitForSingleObject(sei.hProcess, INFINITE);
        let mut code = 1u32;
        let _ = GetExitCodeProcess(sei.hProcess, &mut code);
        let _ = CloseHandle(sei.hProcess);
        Ok(ElevatedRunOutcome::Exited(code))
    }
}

pub fn run_elevated_self(args: &str) -> Result<u32, String> {
    match run_elevated_self_checked(args)? {
        ElevatedRunOutcome::Exited(code) => Ok(code),
        ElevatedRunOutcome::UnconfirmedNoHandle => {
            Err("Elevated helper process handle was unavailable; result unconfirmed".into())
        }
    }
}

const IDLE_TRIM_WS_THRESHOLD_BYTES: usize = 24 * 1024 * 1024;
const IDLE_TRIM_PRESSURE_WS_BYTES: usize = 16 * 1024 * 1024;
const IDLE_TRIM_PRESERVE_WS_BYTES: usize = 128 * 1024 * 1024;
const IDLE_TRIM_COOLDOWN_MS: u64 = 60_000;
static LAST_IDLE_TRIM_TICK_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PRESERVE_WORKING_SET: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Keeps warm WinUI 3 / XAML / DWrite working-set pages resident in Reactor tray mode
/// so right-click menus stay responsive instead of re-faulting evicted pages.
pub fn set_preserve_working_set(preserve: bool) {
    PRESERVE_WORKING_SET.store(preserve, std::sync::atomic::Ordering::SeqCst);
}

pub fn current_working_set_bytes() -> Option<usize> {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    unsafe {
        let mut pmc: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if K32GetProcessMemoryInfo(GetCurrentProcess().0, &mut pmc, pmc.cb) != 0 {
            Some(pmc.WorkingSetSize)
        } else {
            None
        }
    }
}

fn should_idle_trim(
    ws_bytes: Option<usize>,
    mem_load_pct: Option<u8>,
    elapsed_ms: Option<u64>,
) -> bool {
    if elapsed_ms.is_some_and(|ms| ms < IDLE_TRIM_COOLDOWN_MS) {
        return false;
    }
    let threshold = if mem_load_pct.is_some_and(|p| p >= 80) {
        IDLE_TRIM_PRESSURE_WS_BYTES
    } else {
        IDLE_TRIM_WS_THRESHOLD_BYTES
    };
    ws_bytes.is_some_and(|ws| ws > threshold)
}

fn should_idle_trim_with_policy(
    ws_bytes: Option<usize>,
    mem_load_pct: Option<u8>,
    elapsed_ms: Option<u64>,
    preserve_ws: bool,
) -> bool {
    if !preserve_ws {
        return should_idle_trim(ws_bytes, mem_load_pct, elapsed_ms);
    }
    if elapsed_ms.is_some_and(|ms| ms < IDLE_TRIM_COOLDOWN_MS) {
        return false;
    }
    mem_load_pct.is_some_and(|p| p >= 90)
        && ws_bytes.is_some_and(|ws| ws > IDLE_TRIM_PRESERVE_WS_BYTES)
}

/// Empties unused working-set pages once via `SetProcessWorkingSetSizeEx(-1, -1)`
/// (same effect as `EmptyWorkingSet`, without redundant `HeapCompact` or duplicate call).
pub fn trim_working_set() {
    trim_working_set_inner(true);
}

fn trim_working_set_inner(free_com_libraries: bool) {
    use windows::Win32::System::Com::CoFreeUnusedLibrariesEx;
    use windows::Win32::System::Memory::SetProcessWorkingSetSizeEx;
    unsafe {
        if free_com_libraries {
            CoFreeUnusedLibrariesEx(0, 0);
        }
        let proc = GetCurrentProcess();
        let _ = SetProcessWorkingSetSizeEx(proc, usize::MAX, usize::MAX, Default::default());
    }
}

/// Conditionally releases idle NVML/NVAPI resources and empties own working set only when
/// above threshold and past cooldown (decoupled from EcoQoS mode changes).
pub fn trim_idle_memory() {
    if crate::features::app_profiles::is_game_session_active() {
        return;
    }
    shutdown_nvml_idle();
    crate::features::gpu_oc::unload_nvapi();
    let preserve_ws = PRESERVE_WORKING_SET.load(std::sync::atomic::Ordering::Relaxed);
    let now = unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() };
    let prev = LAST_IDLE_TRIM_TICK_MS.load(std::sync::atomic::Ordering::Relaxed);
    let elapsed = (prev != 0).then(|| now.saturating_sub(prev));
    let mem_load = read_ram_stats().map(|(pct, _, _)| pct);
    let will_trim =
        should_idle_trim_with_policy(current_working_set_bytes(), mem_load, elapsed, preserve_ws);
    if !preserve_ws || will_trim {
        crate::hardware::gpu_load::release_gpu_pdh();
    }
    if will_trim {
        LAST_IDLE_TRIM_TICK_MS.store(now.max(1), std::sync::atomic::Ordering::Relaxed);
        trim_working_set_inner(!preserve_ws);
    }
}

/// Brings `hwnd_raw` cleanly to foreground even when launched from Explorer taskbar click.
pub fn focus_hwnd(hwnd_raw: isize) {
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows::Win32::UI::WindowsAndMessaging::{
        AllowSetForegroundWindow, BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId,
        SetForegroundWindow, ASFW_ANY,
    };
    if hwnd_raw == 0 {
        return;
    }
    let hwnd = windows::Win32::Foundation::HWND(hwnd_raw as *mut _);
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let fg = GetForegroundWindow();
        let fg_tid = if !fg.0.is_null() {
            GetWindowThreadProcessId(fg, None)
        } else {
            0
        };
        let cur_tid = GetCurrentThreadId();
        let attached =
            fg_tid != 0 && fg_tid != cur_tid && AttachThreadInput(cur_tid, fg_tid, true).as_bool();
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        if attached {
            let _ = AttachThreadInput(cur_tid, fg_tid, false);
        }
    }
}

static SELF_THROTTLE_STATE: std::sync::Mutex<(bool, bool)> = std::sync::Mutex::new((false, false));

fn apply_self_power_throttling(eco: bool, timer_opt_out: bool) -> bool {
    use windows::Win32::System::Threading::{
        ProcessPowerThrottling, SetProcessInformation, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
    };
    const PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION: u32 = 0x4;
    let state = if timer_opt_out {
        PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED
                | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            StateMask: 0,
        }
    } else {
        PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: if eco {
                PROCESS_POWER_THROTTLING_EXECUTION_SPEED
            } else {
                0
            },
        }
    };
    unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            &state as *const _ as *const _,
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
        .is_ok()
    }
}

/// Enables/disables Windows 11 EcoQoS (Efficiency Mode) for the current process.
pub fn set_efficiency_mode(eco: bool) {
    let mut st = SELF_THROTTLE_STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    st.0 = eco;
    let _ = apply_self_power_throttling(st.0, st.1);
}

/// Opts the current process in or out of Win11 22H2+ timer-resolution throttling without
/// clobbering the tray's desired EcoQoS state.
pub fn set_timer_resolution_opt_out(opt_out: bool) -> bool {
    let mut st = SELF_THROTTLE_STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let ok = apply_self_power_throttling(st.0, opt_out);
    if ok {
        st.1 = opt_out;
    }
    ok
}

/// Ensures the process runs at `NORMAL_PRIORITY_CLASS` (e.g. overriding Task Scheduler's default Below Normal).
pub fn ensure_normal_priority() {
    use windows::Win32::System::Threading::{SetPriorityClass, NORMAL_PRIORITY_CLASS};
    unsafe {
        let _ = SetPriorityClass(GetCurrentProcess(), NORMAL_PRIORITY_CLASS);
    }
}

/// Opts the current latency-sensitive thread (UI/OSD, hotkey WMI listener, WMI worker) out of
/// process-wide EcoQoS so hotkeys and OSD stay instant even at 80-90% CPU load.
pub fn opt_out_thread_efficiency_mode(above_normal: bool) {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadInformation, SetThreadPriority, ThreadPowerThrottling,
        THREAD_POWER_THROTTLING_CURRENT_VERSION, THREAD_POWER_THROTTLING_EXECUTION_SPEED,
        THREAD_POWER_THROTTLING_STATE, THREAD_PRIORITY_ABOVE_NORMAL,
    };
    let state = THREAD_POWER_THROTTLING_STATE {
        Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: 0,
    };
    unsafe {
        let thread = GetCurrentThread();
        let _ = SetThreadInformation(
            thread,
            ThreadPowerThrottling,
            &state as *const _ as *const _,
            std::mem::size_of::<THREAD_POWER_THROTTLING_STATE>() as u32,
        );
        if above_normal {
            let _ = SetThreadPriority(thread, THREAD_PRIORITY_ABOVE_NORMAL);
        }
    }
}

/// True when any window owned by this process is currently in the foreground.
pub fn is_app_foreground() -> bool {
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(fg, Some(&mut pid));
        pid == GetCurrentProcessId()
    }
}

/// Reads Windows lid-close action for (AC, DC): true means "Do nothing" (keep running).
pub fn get_lid_keep_running() -> (bool, bool) {
    use windows::Win32::System::Power::{
        PowerGetActiveScheme, PowerReadACValueIndex, PowerReadDCValueIndex,
    };
    // SUB_BUTTONS = 4f971e89-eebd-4455-a8de-9e59040e7347
    // LIDACTION   = 5ca83367-6e45-459f-a27b-476b1d01c936
    let sub_buttons = GUID::from_u128(0x4f971e89_eebd_4455_a8de_9e59040e7347);
    let lid_action = GUID::from_u128(0x5ca83367_6e45_459f_a27b_476b1d01c936);
    unsafe {
        let mut scheme_ptr: *mut GUID = null_mut();
        if PowerGetActiveScheme(None, &mut scheme_ptr).is_err() || scheme_ptr.is_null() {
            return (false, false);
        }
        let mut ac = 1u32;
        let mut dc = 1u32;
        let _ = PowerReadACValueIndex(
            None,
            Some(scheme_ptr),
            Some(&sub_buttons),
            Some(&lid_action),
            &mut ac,
        );
        let _ = PowerReadDCValueIndex(
            None,
            Some(scheme_ptr),
            Some(&sub_buttons),
            Some(&lid_action),
            &mut dc,
        );
        let _ = windows::Win32::Foundation::LocalFree(windows::Win32::Foundation::HLOCAL(
            scheme_ptr as *mut _,
        ));
        (ac == 0, dc == 0)
    }
}

/// Sets Windows lid-close action: keep_running=true -> Do nothing (0), false -> Sleep (1).
pub fn set_lid_keep_running(on_battery: bool, keep_running: bool) -> Result<(), String> {
    use windows::Win32::System::Power::{
        PowerGetActiveScheme, PowerSetActiveScheme, PowerWriteACValueIndex, PowerWriteDCValueIndex,
    };
    let sub_buttons = GUID::from_u128(0x4f971e89_eebd_4455_a8de_9e59040e7347);
    let lid_action = GUID::from_u128(0x5ca83367_6e45_459f_a27b_476b1d01c936);
    let val = if keep_running { 0u32 } else { 1u32 };
    unsafe {
        let mut scheme_ptr: *mut GUID = null_mut();
        if PowerGetActiveScheme(None, &mut scheme_ptr).is_err() || scheme_ptr.is_null() {
            return Err("Could not read active power scheme".into());
        }
        let err: u32 = if on_battery {
            PowerWriteDCValueIndex(None, scheme_ptr, Some(&sub_buttons), Some(&lid_action), val)
        } else {
            PowerWriteACValueIndex(None, scheme_ptr, Some(&sub_buttons), Some(&lid_action), val).0
        };
        let _ = PowerSetActiveScheme(None, Some(scheme_ptr));
        let _ = windows::Win32::Foundation::LocalFree(windows::Win32::Foundation::HLOCAL(
            scheme_ptr as *mut _,
        ));
        if err != 0 {
            return Err(format!("PowerWrite lid action failed: {err}"));
        }
        Ok(())
    }
}

/// Generates Windows battery report HTML in %TEMP% and opens it in the default browser.
pub fn open_battery_report() -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    let out = std::env::temp_dir().join("magicdeck-battery-report.html");
    let out_str = out.to_string_lossy().to_string();
    let status = std::process::Command::new("powercfg")
        .args(["/batteryreport", "/output", &out_str])
        .creation_flags(0x08000000) // CREATE_NO_WINDOW
        .status()
        .map_err(|e| format!("powercfg failed: {e}"))?;
    if !status.success() {
        return Err("Battery report failed".into());
    }
    open_target_via_shell(&out_str)
}

/// Opens a native Windows folder picker dialog (used for restoring driver backups).
pub fn pick_folder(title: &str) -> Option<String> {
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::{
        FileOpenDialog, IFileOpenDialog, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
    };

    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let should_uninit = hr.is_ok();

    let result = (|| -> Option<String> {
        let dialog: IFileOpenDialog =
            unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()? };
        let title_w = to_wide(title);
        unsafe {
            let _ = dialog.SetTitle(PCWSTR(title_w.as_ptr()));
            if let Ok(opts) = dialog.GetOptions() {
                let _ = dialog.SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM);
            }
            dialog.Show(None).ok()?;
            let item = dialog.GetResult().ok()?;
            let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let path = pwstr.to_string().ok();
            CoTaskMemFree(Some(pwstr.0 as *const _));
            path
        }
    })();

    if should_uninit {
        unsafe { CoUninitialize() };
    }
    result
}

/// Opens a native Windows file picker dialog to select an executable/shortcut for F10-F12.
pub fn pick_program_file(title: &str) -> Option<String> {
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
    use windows::Win32::UI::Shell::{FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH};

    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let should_uninit = hr.is_ok();

    let result = (|| -> Option<String> {
        let dialog: IFileOpenDialog =
            unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()? };
        let title_w = to_wide(title);
        unsafe {
            let _ = dialog.SetTitle(PCWSTR(title_w.as_ptr()));
            let name1 = to_wide("Programs (*.exe;*.lnk;*.bat;*.cmd)");
            let spec1 = to_wide("*.exe;*.lnk;*.bat;*.cmd");
            let name2 = to_wide("All files (*.*)");
            let spec2 = to_wide("*.*");
            let filters = [
                COMDLG_FILTERSPEC {
                    pszName: PCWSTR(name1.as_ptr()),
                    pszSpec: PCWSTR(spec1.as_ptr()),
                },
                COMDLG_FILTERSPEC {
                    pszName: PCWSTR(name2.as_ptr()),
                    pszSpec: PCWSTR(spec2.as_ptr()),
                },
            ];
            let _ = dialog.SetFileTypes(&filters);
            dialog.Show(None).ok()?;
            let item = dialog.GetResult().ok()?;
            let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let path = pwstr.to_string().ok();
            CoTaskMemFree(Some(pwstr.0 as *const _));
            path
        }
    })();

    if should_uninit {
        unsafe { CoUninitialize() };
    }
    result
}

/// Opens a native Windows Save dialog for exporting MagicDeck settings.
pub fn pick_save_settings_file(title: &str, default_name: &str) -> Option<String> {
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
    use windows::Win32::UI::Shell::{FileSaveDialog, IFileSaveDialog, SIGDN_FILESYSPATH};

    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let should_uninit = hr.is_ok();
    let result = (|| -> Option<String> {
        let dialog: IFileSaveDialog =
            unsafe { CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER).ok()? };
        let title_w = to_wide(title);
        let def_w = to_wide(default_name);
        let ext_w = to_wide("txt");
        let name1 = to_wide("MagicDeck settings (*.txt)");
        let spec1 = to_wide("*.txt");
        let name2 = to_wide("All files (*.*)");
        let spec2 = to_wide("*.*");
        let filters = [
            COMDLG_FILTERSPEC {
                pszName: PCWSTR(name1.as_ptr()),
                pszSpec: PCWSTR(spec1.as_ptr()),
            },
            COMDLG_FILTERSPEC {
                pszName: PCWSTR(name2.as_ptr()),
                pszSpec: PCWSTR(spec2.as_ptr()),
            },
        ];
        unsafe {
            let _ = dialog.SetTitle(PCWSTR(title_w.as_ptr()));
            let _ = dialog.SetFileName(PCWSTR(def_w.as_ptr()));
            let _ = dialog.SetDefaultExtension(PCWSTR(ext_w.as_ptr()));
            let _ = dialog.SetFileTypes(&filters);
            dialog.Show(None).ok()?;
            let item = dialog.GetResult().ok()?;
            let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let path = pwstr.to_string().ok();
            CoTaskMemFree(Some(pwstr.0 as *const _));
            path
        }
    })();
    if should_uninit {
        unsafe { CoUninitialize() };
    }
    result
}

/// Opens a native Windows Open dialog for importing MagicDeck settings.
pub fn pick_open_settings_file(title: &str) -> Option<String> {
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
    use windows::Win32::UI::Shell::{FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH};

    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let should_uninit = hr.is_ok();
    let result = (|| -> Option<String> {
        let dialog: IFileOpenDialog =
            unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()? };
        let title_w = to_wide(title);
        let name1 = to_wide("MagicDeck settings (*.txt)");
        let spec1 = to_wide("*.txt");
        let name2 = to_wide("All files (*.*)");
        let spec2 = to_wide("*.*");
        let filters = [
            COMDLG_FILTERSPEC {
                pszName: PCWSTR(name1.as_ptr()),
                pszSpec: PCWSTR(spec1.as_ptr()),
            },
            COMDLG_FILTERSPEC {
                pszName: PCWSTR(name2.as_ptr()),
                pszSpec: PCWSTR(spec2.as_ptr()),
            },
        ];
        unsafe {
            let _ = dialog.SetTitle(PCWSTR(title_w.as_ptr()));
            let _ = dialog.SetFileTypes(&filters);
            dialog.Show(None).ok()?;
            let item = dialog.GetResult().ok()?;
            let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let path = pwstr.to_string().ok();
            CoTaskMemFree(Some(pwstr.0 as *const _));
            path
        }
    })();
    if should_uninit {
        unsafe { CoUninitialize() };
    }
    result
}

/// Opens a native Windows Save dialog for exporting JSON rule files.
pub fn pick_save_json_file(title: &str, default_name: &str) -> Option<String> {
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
    use windows::Win32::UI::Shell::{FileSaveDialog, IFileSaveDialog, SIGDN_FILESYSPATH};

    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let should_uninit = hr.is_ok();
    let result = (|| -> Option<String> {
        let dialog: IFileSaveDialog =
            unsafe { CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER).ok()? };
        let title_w = to_wide(title);
        let def_w = to_wide(default_name);
        let ext_w = to_wide("json");
        let name1 = to_wide("JSON 规则文件 (*.json)");
        let spec1 = to_wide("*.json");
        let name2 = to_wide("All files (*.*)");
        let spec2 = to_wide("*.*");
        let filters = [
            COMDLG_FILTERSPEC {
                pszName: PCWSTR(name1.as_ptr()),
                pszSpec: PCWSTR(spec1.as_ptr()),
            },
            COMDLG_FILTERSPEC {
                pszName: PCWSTR(name2.as_ptr()),
                pszSpec: PCWSTR(spec2.as_ptr()),
            },
        ];
        unsafe {
            let _ = dialog.SetTitle(PCWSTR(title_w.as_ptr()));
            let _ = dialog.SetFileName(PCWSTR(def_w.as_ptr()));
            let _ = dialog.SetDefaultExtension(PCWSTR(ext_w.as_ptr()));
            let _ = dialog.SetFileTypes(&filters);
            dialog.Show(None).ok()?;
            let item = dialog.GetResult().ok()?;
            let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let path = pwstr.to_string().ok();
            CoTaskMemFree(Some(pwstr.0 as *const _));
            path
        }
    })();
    if should_uninit {
        unsafe { CoUninitialize() };
    }
    result
}

/// Opens a native Windows Open dialog for importing JSON rule files.
pub fn pick_open_json_file(title: &str) -> Option<String> {
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
    use windows::Win32::UI::Shell::{FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH};

    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let should_uninit = hr.is_ok();
    let result = (|| -> Option<String> {
        let dialog: IFileOpenDialog =
            unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()? };
        let title_w = to_wide(title);
        let name1 = to_wide("JSON 规则文件 (*.json)");
        let spec1 = to_wide("*.json");
        let name2 = to_wide("All files (*.*)");
        let spec2 = to_wide("*.*");
        let filters = [
            COMDLG_FILTERSPEC {
                pszName: PCWSTR(name1.as_ptr()),
                pszSpec: PCWSTR(spec1.as_ptr()),
            },
            COMDLG_FILTERSPEC {
                pszName: PCWSTR(name2.as_ptr()),
                pszSpec: PCWSTR(spec2.as_ptr()),
            },
        ];
        unsafe {
            let _ = dialog.SetTitle(PCWSTR(title_w.as_ptr()));
            let _ = dialog.SetFileTypes(&filters);
            dialog.Show(None).ok()?;
            let item = dialog.GetResult().ok()?;
            let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let path = pwstr.to_string().ok();
            CoTaskMemFree(Some(pwstr.0 as *const _));
            path
        }
    })();
    if should_uninit {
        unsafe { CoUninitialize() };
    }
    result
}

/// Opens a file dialog to choose an `.icc` or `.icm` display color profile.
pub fn pick_icc_file(title: &str) -> Option<String> {
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
    use windows::Win32::UI::Shell::{FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH};

    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let should_uninit = hr.is_ok();
    let result = (|| -> Option<String> {
        let dialog: IFileOpenDialog =
            unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()? };
        let title_w = to_wide(title);
        let name1 = to_wide("Color profiles (*.icc; *.icm)");
        let spec1 = to_wide("*.icc;*.icm");
        let filters = [COMDLG_FILTERSPEC {
            pszName: PCWSTR(name1.as_ptr()),
            pszSpec: PCWSTR(spec1.as_ptr()),
        }];
        unsafe {
            let _ = dialog.SetTitle(PCWSTR(title_w.as_ptr()));
            let _ = dialog.SetFileTypes(&filters);
            dialog.Show(None).ok()?;
            let item = dialog.GetResult().ok()?;
            let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let path = pwstr.to_string().ok();
            CoTaskMemFree(Some(pwstr.0 as *const _));
            path
        }
    })();
    if should_uninit {
        unsafe { CoUninitialize() };
    }
    result
}

pub fn reboot_system() -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new("shutdown.exe")
        .args(["/r", "/t", "0"])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("Failed to restart Windows: {e}"))?;
    Ok(())
}

/// Reboots directly into UEFI firmware settings (`shutdown.exe /r /fw /t 0`).
pub fn reboot_to_uefi() -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let output = std::process::Command::new("shutdown.exe")
        .args(["/r", "/fw", "/t", "0"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("Failed to reboot into UEFI: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!(
                "shutdown /r /fw failed with code {:?}",
                output.status.code()
            )
        } else {
            stderr
        });
    }
    Ok(())
}

/// Triggers Windows graphics driver reset (`Win+Ctrl+Shift+B`) to recover HDMI/USB-C audio or display glitches.
pub fn reset_gpu_driver() -> Result<(), String> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_B,
        VK_LCONTROL, VK_LSHIFT, VK_LWIN,
    };

    let key = |vk: VIRTUAL_KEY, up: bool| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    Default::default()
                },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };

    let inputs = [
        key(VK_LWIN, false),
        key(VK_LCONTROL, false),
        key(VK_LSHIFT, false),
        key(VK_B, false),
        key(VK_B, true),
        key(VK_LSHIFT, true),
        key(VK_LCONTROL, true),
        key(VK_LWIN, true),
    ];
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent != inputs.len() as u32 {
        return Err("Failed to send Win+Ctrl+Shift+B".into());
    }
    Ok(())
}

/// Reads physical RAM usage: `(percent_used, used_gib, total_gib)`.
pub fn read_ram_stats() -> Option<(u8, f32, f32)> {
    let mut mem = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    if unsafe { GlobalMemoryStatusEx(&mut mem) }.is_err() || mem.ullTotalPhys == 0 {
        return None;
    }
    let total_gib = mem.ullTotalPhys as f64 / (1024.0 * 1024.0 * 1024.0);
    let avail_gib = mem.ullAvailPhys as f64 / (1024.0 * 1024.0 * 1024.0);
    let used_gib = (total_gib - avail_gib).max(0.0);
    let pct = mem.dwMemoryLoad.min(100) as u8;
    Some((pct, used_gib as f32, total_gib as f32))
}

/// Triggers the native Windows Clipboard History (`Win+V`) overlay.
pub fn trigger_win_v() -> Result<(), String> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY,
        VK_LWIN, VK_V,
    };

    let key = |vk: VIRTUAL_KEY, up: bool| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    Default::default()
                },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };

    let inputs = [
        key(VK_LWIN, false),
        key(VK_V, false),
        key(VK_V, true),
        key(VK_LWIN, true),
    ];
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent != inputs.len() as u32 {
        return Err("Failed to send Win+V".into());
    }
    Ok(())
}

/// Copies UTF-8 text to the Windows clipboard as `CF_UNICODETEXT`.
pub fn copy_text_to_clipboard(text: &str) -> Result<(), String> {
    #[link(name = "user32")]
    extern "system" {
        fn OpenClipboard(hwnd_new_owner: *mut std::ffi::c_void) -> i32;
        fn EmptyClipboard() -> i32;
        fn SetClipboardData(format: u32, hmem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
        fn CloseClipboard() -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalAlloc(flags: u32, bytes: usize) -> *mut std::ffi::c_void;
        fn GlobalLock(hmem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
        fn GlobalUnlock(hmem: *mut std::ffi::c_void) -> i32;
        fn GlobalFree(hmem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    }

    const CF_UNICODETEXT: u32 = 13;
    const GMEM_MOVEABLE: u32 = 0x0002;

    let wide = to_wide(text);
    let byte_len = wide
        .len()
        .checked_mul(std::mem::size_of::<u16>())
        .ok_or_else(|| "Clipboard text too large".to_string())?;

    unsafe {
        let mut opened = false;
        for _ in 0..5 {
            if OpenClipboard(null_mut()) != 0 {
                opened = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if !opened {
            return Err("无法打开系统剪贴板".into());
        }

        let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len);
        if hmem.is_null() {
            let _ = CloseClipboard();
            return Err("剪贴板内存分配失败".into());
        }

        let dst = GlobalLock(hmem) as *mut u16;
        if dst.is_null() {
            let _ = GlobalFree(hmem);
            let _ = CloseClipboard();
            return Err("无法锁定剪贴板缓冲区".into());
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
        let _ = GlobalUnlock(hmem);

        let _ = EmptyClipboard();
        let set_res = SetClipboardData(CF_UNICODETEXT, hmem);
        let _ = CloseClipboard();
        if set_res.is_null() {
            let _ = GlobalFree(hmem);
            return Err("写入系统剪贴板失败".into());
        }
    }
    Ok(())
}

/// Attaches stdout/stderr to the parent console when a GUI-subsystem binary handles CLI flags.
pub fn attach_parent_console() {
    extern "system" {
        fn AttachConsole(dw_process_id: u32) -> i32;
    }
    unsafe {
        let _ = AttachConsole(0xFFFF_FFFF);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_formats_power_scheme_guids() {
        let g = parse_guid("{381B4222-F694-41F0-9685-FF5BB260DF2E}").unwrap();
        assert_eq!(format_guid(&g), BALANCED_SCHEME_GUID);
        assert!(parse_guid("not-a-guid").is_none());
        assert!(parse_guid("381b4222").is_none());
    }

    #[test]
    fn parses_cm_power_data_for_d0_and_d3cold() {
        let mut buf = [0u8; 56];
        buf[0..4].copy_from_slice(&56u32.to_le_bytes());

        // D0 = Active
        buf[4..8].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(parse_cm_power_data(&buf), DgpuPowerState::Active);

        // D3 = Sleeping (D3cold)
        buf[4..8].copy_from_slice(&4u32.to_le_bytes());
        assert_eq!(parse_cm_power_data(&buf), DgpuPowerState::Sleeping);

        // Unspecified (0) or truncated buffer -> Unknown
        buf[4..8].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(parse_cm_power_data(&buf), DgpuPowerState::Unknown);
        assert_eq!(parse_cm_power_data(&buf[..16]), DgpuPowerState::Unknown);
    }

    #[test]
    fn idle_trim_respects_cooldown_threshold_and_pressure() {
        // Unknown WS -> skip conservatively
        assert!(!should_idle_trim(None, Some(50), None));
        // Inside 60s cooldown -> skip even when WS is large
        assert!(!should_idle_trim(
            Some(64 * 1024 * 1024),
            Some(90),
            Some(30_000)
        ));
        // Normal memory pressure: 24 MiB threshold
        assert!(!should_idle_trim(Some(20 * 1024 * 1024), Some(50), None));
        assert!(should_idle_trim(
            Some(25 * 1024 * 1024),
            Some(50),
            Some(60_000)
        ));
        // High memory pressure (>=80%): 16 MiB threshold
        assert!(!should_idle_trim(Some(15 * 1024 * 1024), Some(85), None));
        assert!(should_idle_trim(Some(20 * 1024 * 1024), Some(85), None));
        // Preserved WinUI working set skips normal trimming and only trims under extreme pressure
        assert!(!should_idle_trim_with_policy(
            Some(64 * 1024 * 1024),
            Some(85),
            Some(120_000),
            true
        ));
        assert!(!should_idle_trim_with_policy(
            Some(140 * 1024 * 1024),
            Some(80),
            Some(120_000),
            true
        ));
        assert!(should_idle_trim_with_policy(
            Some(140 * 1024 * 1024),
            Some(92),
            Some(120_000),
            true
        ));
    }

    #[test]
    fn win_arg_quoting_preserves_spaces_quotes_and_trailing_backslashes() {
        assert_eq!(quote_win_arg("plain"), "plain");
        assert_eq!(quote_win_arg(""), "\"\"");
        assert_eq!(quote_win_arg("hello world"), "\"hello world\"");
        assert_eq!(quote_win_arg("C:\\My Folder\\"), "\"C:\\My Folder\\\\\"");
        assert_eq!(quote_win_arg("a\"b"), "\"a\\\"b\"");
        assert_eq!(
            join_win_args(&["--set-backup-drivers", "D:\\My Backups\\"]),
            "--set-backup-drivers \"D:\\My Backups\\\\\""
        );
    }
}
