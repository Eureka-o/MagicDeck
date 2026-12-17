//! Battery driver health (`IOCTL_BATTERY_QUERY_*`) and AC/battery status (`GetSystemPowerStatus`).

use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatteryStatus {
    pub plugged_in: bool,
    pub charging: bool,
    pub percent: Option<u8>,
    pub time_left_minutes: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatteryHealth {
    pub designed_mwh: u32,
    pub full_mwh: u32,
    pub cycles: Option<u32>,
    pub health_percent: u32,
}

pub fn read_power_status() -> BatteryStatus {
    unsafe {
        use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
        let mut st = SYSTEM_POWER_STATUS::default();
        if GetSystemPowerStatus(&mut st).is_err() {
            return BatteryStatus {
                plugged_in: true,
                charging: false,
                percent: None,
                time_left_minutes: None,
            };
        }
        let unknown = 255u8;
        let charging_flag = 8u8;
        BatteryStatus {
            plugged_in: st.ACLineStatus != 0,
            charging: st.BatteryFlag != unknown && (st.BatteryFlag & charging_flag) != 0,
            percent: if st.BatteryLifePercent <= 100 {
                Some(st.BatteryLifePercent)
            } else {
                None
            },
            time_left_minutes: if st.BatteryLifeTime > 0 && st.BatteryLifeTime != u32::MAX {
                Some(st.BatteryLifeTime / 60)
            } else {
                None
            },
        }
    }
}

pub fn compute_health_percent(full_mwh: u32, designed_mwh: u32) -> u32 {
    if designed_mwh == 0 {
        return 0;
    }
    ((100.0 * full_mwh as f64) / designed_mwh as f64).round() as u32
}

pub fn decode_cycle_count(raw: u32) -> Option<u32> {
    if raw == 0 || raw == u32::MAX {
        None
    } else {
        Some(raw)
    }
}

pub fn decode_rate_watts(raw_mw: i32) -> f64 {
    const UNKNOWN_RATE: i32 = i32::MIN; // 0x80000000
    if raw_mw == UNKNOWN_RATE {
        0.0
    } else {
        raw_mw as f64 / 1000.0
    }
}

pub fn read_health() -> Option<BatteryHealth> {
    first_battery(|device, tag| {
        let info = read_information(device, tag)?;
        Some(BatteryHealth {
            designed_mwh: info.designed_capacity,
            full_mwh: info.full_charged_capacity,
            cycles: decode_cycle_count(info.cycle_count),
            health_percent: compute_health_percent(info.full_charged_capacity, info.designed_capacity),
        })
    })
}

pub fn read_charge_watts() -> Option<f64> {
    first_battery(|device, tag| {
        let _info = read_information(device, tag)?;
        let wait = BatteryWaitStatus {
            tag,
            timeout: 0,
            power_state: 0,
            low_capacity: 0,
            high_capacity: 0,
        };
        let mut status = BatteryIoStatus::default();
        let mut returned = 0u32;
        const QUERY_STATUS: u32 = 0x29404C;
        let ok = unsafe {
            windows::Win32::System::IO::DeviceIoControl(
                device,
                QUERY_STATUS,
                Some(&wait as *const _ as *const _),
                std::mem::size_of::<BatteryWaitStatus>() as u32,
                Some(&mut status as *mut _ as *mut _),
                std::mem::size_of::<BatteryIoStatus>() as u32,
                Some(&mut returned),
                None,
            )
            .is_ok()
        };
        if !ok || status.capacity == u32::MAX {
            return None;
        }
        Some(decode_rate_watts(status.rate))
    })
}

#[repr(C)]
struct BatteryQuery {
    tag: u32,
    level: i32,
    at_rate: i32,
}

#[repr(C)]
#[derive(Default)]
struct BatteryInformation {
    capabilities: u32,
    technology: u8,
    reserved: [u8; 3],
    chemistry: u32,
    designed_capacity: u32,
    full_charged_capacity: u32,
    default_alert1: u32,
    default_alert2: u32,
    critical_bias: u32,
    cycle_count: u32,
}

#[repr(C)]
struct BatteryWaitStatus {
    tag: u32,
    timeout: u32,
    power_state: u32,
    low_capacity: u32,
    high_capacity: u32,
}

#[repr(C)]
#[derive(Default)]
struct BatteryIoStatus {
    power_state: u32,
    capacity: u32,
    voltage: u32,
    rate: i32,
}

fn read_information(
    device: windows::Win32::Foundation::HANDLE,
    tag: u32,
) -> Option<BatteryInformation> {
    const QUERY_INFORMATION: u32 = 0x294044;
    let query = BatteryQuery {
        tag,
        level: 0,
        at_rate: 0,
    };
    let mut info = BatteryInformation::default();
    let mut returned = 0u32;
    let ok = unsafe {
        windows::Win32::System::IO::DeviceIoControl(
            device,
            QUERY_INFORMATION,
            Some(&query as *const _ as *const _),
            std::mem::size_of::<BatteryQuery>() as u32,
            Some(&mut info as *mut _ as *mut _),
            std::mem::size_of::<BatteryInformation>() as u32,
            Some(&mut returned),
            None,
        )
        .is_ok()
    };
    if !ok
        || info.designed_capacity == 0
        || info.designed_capacity == u32::MAX
        || info.full_charged_capacity == 0
        || info.full_charged_capacity == u32::MAX
    {
        None
    } else {
        Some(info)
    }
}

fn first_battery<T>(mut reader: impl FnMut(windows::Win32::Foundation::HANDLE, u32) -> Option<T>) -> Option<T> {
    use windows::core::{GUID, PCWSTR};
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::IO::DeviceIoControl;

    // GUID_DEVICE_BATTERY: 72631E54-78A4-11D0-BCF7-00AA00B7B32A
    let class_guid = GUID::from_u128(0x72631e54_78a4_11d0_bcf7_00aa00b7b32a);
    let paths = super::win32::device_interface_paths(&class_guid);
    const QUERY_TAG: u32 = 0x294040;
    const GENERIC_READ: u32 = 0x8000_0000;

    for path in paths {
        let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        let handle = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            )
        };
        let Ok(handle) = handle else { continue };
        let mut wait = 0u32;
        let mut tag = 0u32;
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                QUERY_TAG,
                Some(&mut wait as *mut _ as *mut _),
                4,
                Some(&mut tag as *mut _ as *mut _),
                4,
                Some(&mut returned),
                None,
            )
            .is_ok()
        };
        let result = if ok && tag != 0 {
            reader(handle, tag)
        } else {
            None
        };
        unsafe { let _ = CloseHandle(handle); }
        if result.is_some() {
            return result;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_battery_health_percent_safely() {
        assert_eq!(compute_health_percent(75_000, 75_000), 100);
        assert_eq!(compute_health_percent(67_500, 75_000), 90);
        assert_eq!(compute_health_percent(76_000, 75_000), 101);
        assert_eq!(compute_health_percent(50_000, 0), 0);
    }

    #[test]
    fn decodes_cycle_count_and_charge_rate() {
        assert_eq!(decode_cycle_count(0), None);
        assert_eq!(decode_cycle_count(u32::MAX), None);
        assert_eq!(decode_cycle_count(142), Some(142));

        assert_eq!(decode_rate_watts(i32::MIN), 0.0);
        assert!((decode_rate_watts(45_500) - 45.5).abs() < 1e-6);
        assert!((decode_rate_watts(-18_250) + 18.25).abs() < 1e-6);
    }

    #[test]
    fn battery_ioctl_structs_have_expected_abi_sizes() {
        assert_eq!(std::mem::size_of::<BatteryQuery>(), 12);
        assert_eq!(std::mem::size_of::<BatteryInformation>(), 36);
        assert_eq!(std::mem::size_of::<BatteryWaitStatus>(), 20);
        assert_eq!(std::mem::size_of::<BatteryIoStatus>(), 16);
    }
}
