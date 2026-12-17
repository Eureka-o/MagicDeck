use std::ffi::c_void;
use windows_sys::Win32::{
    Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE},
    System::SystemInformation::GetTickCount64,
};

pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

pub(crate) fn last_error() -> String {
    let code = unsafe { GetLastError() };
    format!("Win32 error {code}")
}

pub(crate) struct Handle(pub HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

pub fn set_eco_qos(pid: Option<u32>, enabled: bool) -> Result<(), String> {
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, ProcessPowerThrottling, SetProcessInformation,
        PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        PROCESS_POWER_THROTTLING_STATE, PROCESS_SET_INFORMATION,
    };
    let handle = match pid {
        Some(id) => {
            let h = unsafe { OpenProcess(PROCESS_SET_INFORMATION, 0, id) };
            if h.is_null() {
                return Err(last_error());
            }
            Some(Handle(h))
        }
        None => None,
    };
    let raw = handle
        .as_ref()
        .map_or_else(|| unsafe { GetCurrentProcess() }, |h| h.0);
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: if enabled {
            PROCESS_POWER_THROTTLING_EXECUTION_SPEED
        } else {
            0
        },
    };
    let ok = unsafe {
        SetProcessInformation(
            raw,
            ProcessPowerThrottling,
            (&state as *const PROCESS_POWER_THROTTLING_STATE).cast::<c_void>(),
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    };
    if ok == 0 {
        return Err(last_error());
    }
    Ok(())
}

#[allow(dead_code)]
pub(crate) fn tick_ms() -> u64 {
    unsafe { GetTickCount64() }
}
