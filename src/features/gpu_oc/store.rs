//! One mutex for the tray, UI, startup and elevated helpers. Abandoned owners
//! leave a journal to inspect under the same lock.
use super::offsets::{Journal, Pending};
use crate::native::registry::{self, H_SUPER_KEY};
use crate::native::{named_mutex, sys_util::wide};
use std::ptr::null_mut;
use windows_sys::Win32::{
    Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS},
    System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_NOEXPAND, RRF_RT_REG_DWORD, RRF_RT_REG_SZ},
};

// Settings backup/import enumerates values on the parent, never this recovery subkey.
const KEY: &str = r"Software\MagicDeck\GpuOc";
const PENDING: &str = "PendingOffsetsV1";
const CORE: &str = "GpuOc.CoreMhz";
const MEM: &str = "GpuOc.MemMhz";

pub(super) struct Guard {
    _lock: named_mutex::Guard,
}

impl Guard {
    pub(super) fn acquire() -> Result<Self, String> {
        Ok(Self { _lock: named_mutex::Guard::acquire(r"Global\MagicDeck.GpuOc.V1", 5000)? })
    }
}

// A missing record is different from an inaccessible, oversized or malformed one.
impl Journal for Guard {
    fn load(&self) -> Result<Option<Pending>, String> {
        let mut buf = [0u16; 512];
        let mut bytes = std::mem::size_of_val(&buf) as u32;
        let rc = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER, wide(KEY).as_ptr(), wide(PENDING).as_ptr(),
                RRF_RT_REG_SZ | RRF_NOEXPAND, null_mut(), buf.as_mut_ptr().cast(), &mut bytes,
            )
        };
        if rc == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        let n = bytes as usize / 2;
        if rc != ERROR_SUCCESS || bytes % 2 != 0 || !(2..=buf.len()).contains(&n) || buf[n - 1] != 0 {
            return Err(format!("Invalid or unreadable GPU recovery record ({rc})"));
        }
        let raw = String::from_utf16(&buf[..n - 1]).map_err(|e| e.to_string())?;
        serde_json::from_str(&raw).map(Some).map_err(|e| format!("Invalid GPU recovery record: {e}"))
    }

    fn store(&mut self, pending: Option<Pending>) -> Result<(), String> {
        let raw = pending.map(|p| serde_json::to_string(&p)).transpose().map_err(|e| e.to_string())?;
        registry::write_hkcu_string(KEY, PENDING, raw.as_deref())
    }
}

fn read_mhz(name: &str) -> Result<Option<u32>, String> {
    let mut value = 0u32;
    let mut bytes = 4;
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER, wide(H_SUPER_KEY).as_ptr(), wide(name).as_ptr(),
            RRF_RT_REG_DWORD, null_mut(), (&mut value as *mut u32).cast(), &mut bytes,
        )
    };
    match rc {
        ERROR_SUCCESS if bytes == 4 => Ok(Some(value)),
        ERROR_FILE_NOT_FOUND => Ok(None),
        _ => Err(format!("Invalid or unreadable {name} ({rc})")),
    }
}

pub(super) fn configured_mhz() -> Option<(i32, i32)> {
    let core = i32::try_from(read_mhz(CORE).ok()??).ok()?;
    let mem = i32::try_from(read_mhz(MEM).ok()??).ok()?;
    super::valid_mhz((core, mem)).then_some((core, mem))
}

pub(super) fn save_mhz(pair: (i32, i32)) -> Result<(), String> {
    let old = read_mhz(CORE)?;
    registry::write_hkcu_dword(H_SUPER_KEY, CORE, Some(pair.0 as u32))?;
    if let Err(e) = registry::write_hkcu_dword(H_SUPER_KEY, MEM, Some(pair.1 as u32)) {
        registry::write_hkcu_dword(H_SUPER_KEY, CORE, old)?;
        return Err(e);
    }
    if configured_mhz() != Some(pair) {
        return Err("Saved GPU clock preferences could not be verified".into());
    }
    Ok(())
}
