//! Windows Registry settings persistence in `HKCU\Software\MagicDeck`
//! plus `HKLM` hardware/system queries and driver switches.

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
    RegSetValueExW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE,
    REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE,
};

const APP_KEY: &str = r"Software\MagicDeck";
pub const H_SUPER_KEY: &str = APP_KEY;

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn open_key(root: HKEY, subkey: &str, write: bool) -> Result<HKEY, String> {
    let wide = to_wide(subkey);
    let mut hkey = HKEY::default();
    let res = unsafe {
        if write {
            RegCreateKeyExW(
                root,
                PCWSTR(wide.as_ptr()),
                0,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_READ | KEY_WRITE,
                None,
                &mut hkey,
                None,
            )
        } else {
            RegOpenKeyExW(root, PCWSTR(wide.as_ptr()), 0, KEY_READ, &mut hkey)
        }
    };
    if res.is_err() {
        return Err(format!("Registry open failed for {subkey}: {res:?}"));
    }
    Ok(hkey)
}

pub fn get_hkcu_string(name: &str) -> Option<String> {
    get_string(HKEY_CURRENT_USER, APP_KEY, name)
}

pub fn set_hkcu_string(name: &str, value: Option<&str>) {
    let _ = set_string(HKEY_CURRENT_USER, APP_KEY, name, value);
}

pub fn get_hkcu_dword(name: &str) -> Option<u32> {
    get_dword(HKEY_CURRENT_USER, APP_KEY, name)
}

pub fn set_hkcu_dword(name: &str, value: Option<u32>) {
    let _ = set_dword(HKEY_CURRENT_USER, APP_KEY, name, value);
}

pub fn get_hkcu_bool(name: &str) -> Option<bool> {
    get_hkcu_dword(name).map(|v| v != 0)
}

pub fn set_hkcu_bool(name: &str, value: Option<bool>) {
    set_hkcu_dword(name, value.map(|b| if b { 1 } else { 0 }));
}

pub fn get_hklm_string(subkey: &str, name: &str) -> Option<String> {
    get_string(HKEY_LOCAL_MACHINE, subkey, name)
}

pub fn get_hklm_dword(subkey: &str, name: &str) -> Option<u32> {
    get_dword(HKEY_LOCAL_MACHINE, subkey, name)
}

pub fn hklm_key_exists(subkey: &str) -> bool {
    if let Ok(k) = open_key(HKEY_LOCAL_MACHINE, subkey, false) {
        unsafe { let _ = RegCloseKey(k); }
        true
    } else {
        false
    }
}

pub fn set_hklm_dword(subkey: &str, name: &str, value: u32) -> Result<(), String> {
    set_dword(HKEY_LOCAL_MACHINE, subkey, name, Some(value))
}

pub fn read_hkcu_string(subkey: &str, name: &str) -> Option<String> {
    get_string(HKEY_CURRENT_USER, subkey, name)
}

/// Recovery decisions must distinguish an absent value from a failed or malformed read.
pub(crate) fn read_hkcu_string_checked(subkey: &str, name: &str) -> Result<Option<String>, String> {
    use windows::Win32::System::Registry::{RegGetValueW, RRF_RT_REG_SZ};
    let key = to_wide(subkey);
    let field = to_wide(name);
    let mut bytes = 0;
    let query = |data, len: &mut u32| unsafe {
        RegGetValueW(HKEY_CURRENT_USER, PCWSTR(key.as_ptr()), PCWSTR(field.as_ptr()),
            RRF_RT_REG_SZ, None, data, Some(len))
    };
    let rc = query(None, &mut bytes);
    if rc == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if rc.is_err() || bytes > 1024 * 1024 || bytes % 2 != 0 {
        return Err(format!("Cannot size {name}: {rc:?}"));
    }
    let mut buf = vec![0u16; bytes as usize / 2 + 1];
    bytes = (buf.len() * 2) as u32;
    let rc = query(Some(buf.as_mut_ptr().cast()), &mut bytes);
    if rc.is_err() || bytes % 2 != 0 || bytes as usize > buf.len() * 2 {
        return Err(format!("Cannot read {name}: {rc:?}"));
    }
    buf.truncate(bytes as usize / 2);
    if buf.last() == Some(&0) {
        buf.pop();
    }
    String::from_utf16(&buf).map(Some).map_err(|e| format!("Invalid {name}: {e}"))
}

pub(crate) fn read_hkcu_dword_checked(subkey: &str, name: &str) -> Result<Option<u32>, String> {
    use windows::Win32::System::Registry::{RegGetValueW, RRF_RT_REG_DWORD};
    let key = to_wide(subkey);
    let field = to_wide(name);
    let mut value = 0u32;
    let mut bytes = 4;
    let rc = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, PCWSTR(key.as_ptr()), PCWSTR(field.as_ptr()),
            RRF_RT_REG_DWORD, None, Some((&mut value as *mut u32).cast()), Some(&mut bytes))
    };
    if rc == ERROR_FILE_NOT_FOUND {
        Ok(None)
    } else if rc.is_ok() && bytes == 4 {
        Ok(Some(value))
    } else {
        Err(format!("Cannot read {name}: {rc:?}"))
    }
}

pub fn write_hkcu_string(subkey: &str, name: &str, value: Option<&str>) -> Result<(), String> {
    set_string(HKEY_CURRENT_USER, subkey, name, value)
}

/// Reads an HKCU `REG_SZ` or `REG_EXPAND_SZ` value together with its exact registry type.
pub(crate) fn read_hkcu_string_typed(
    subkey: &str,
    name: &str,
) -> Result<Option<(String, u32)>, String> {
    use windows::Win32::System::Registry::REG_EXPAND_SZ;
    let wide = to_wide(subkey);
    let mut hkey = HKEY::default();
    let open_res =
        unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(wide.as_ptr()), 0, KEY_READ, &mut hkey) };
    if open_res == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if open_res.is_err() {
        return Err(format!("Registry open failed for {subkey}: {open_res:?}"));
    }
    let wname = to_wide(name);
    let mut ty = REG_VALUE_TYPE::default();
    let mut size = 0u32;
    let res = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(wname.as_ptr()),
            None,
            Some(&mut ty),
            None,
            Some(&mut size),
        )
    };
    if res == ERROR_FILE_NOT_FOUND {
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        return Ok(None);
    }
    if res.is_err() {
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        return Err(format!("Registry query failed for {subkey}\\{name}: {res:?}"));
    }
    if ty != REG_SZ && ty != REG_EXPAND_SZ {
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        return Ok(None);
    }
    if size == 0 {
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        return Ok(Some((String::new(), ty.0)));
    }
    let mut buf = vec![0u16; (size as usize + 1) / 2];
    let mut buf_bytes = (buf.len() * 2) as u32;
    let res2 = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(wname.as_ptr()),
            None,
            Some(&mut ty),
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut buf_bytes),
        )
    };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    if res2 == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if res2.is_err() {
        return Err(format!("Registry read failed for {subkey}\\{name}: {res2:?}"));
    }
    if ty != REG_SZ && ty != REG_EXPAND_SZ {
        return Ok(None);
    }
    let units = (buf_bytes as usize / 2).min(buf.len());
    let slice = &buf[..units];
    let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    Ok(Some((String::from_utf16_lossy(&slice[..end]), ty.0)))
}

/// Writes or deletes an HKCU string value preserving `reg_type` (`REG_SZ` vs `REG_EXPAND_SZ`).
pub(crate) fn write_hkcu_string_typed(
    subkey: &str,
    name: &str,
    value: Option<&str>,
    reg_type: u32,
) -> Result<(), String> {
    let hkey = if value.is_some() {
        open_key(HKEY_CURRENT_USER, subkey, true)?
    } else {
        let wide = to_wide(subkey);
        let mut h = HKEY::default();
        let rc = unsafe {
            RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(wide.as_ptr()), 0, KEY_WRITE, &mut h)
        };
        if rc == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        if rc.is_err() {
            return Err(format!("Registry open failed for {subkey}: {rc:?}"));
        }
        h
    };
    let wname = to_wide(name);
    let res = unsafe {
        match value {
            Some(v) => {
                let wval = to_wide(v);
                let bytes =
                    std::slice::from_raw_parts(wval.as_ptr() as *const u8, wval.len() * 2);
                RegSetValueExW(
                    hkey,
                    PCWSTR(wname.as_ptr()),
                    0,
                    REG_VALUE_TYPE(reg_type),
                    Some(bytes),
                )
            }
            None => RegDeleteValueW(hkey, PCWSTR(wname.as_ptr())),
        }
    };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    if res.is_err() && (value.is_some() || res != ERROR_FILE_NOT_FOUND) {
        return Err(format!(
            "Failed to {} registry string {name}: {res:?}",
            if value.is_some() { "write" } else { "delete" }
        ));
    }
    Ok(())
}

pub fn read_hkcu_dword(subkey: &str, name: &str) -> Option<u32> {
    get_dword(HKEY_CURRENT_USER, subkey, name)
}

pub fn write_hkcu_dword(subkey: &str, name: &str, value: Option<u32>) -> Result<(), String> {
    set_dword(HKEY_CURRENT_USER, subkey, name, value)
}

pub fn read_hkcu_flag(subkey: &str, name: &str) -> Option<bool> {
    get_dword(HKEY_CURRENT_USER, subkey, name).map(|v| v != 0)
}

pub fn write_hkcu_flag(subkey: &str, name: &str, value: Option<bool>) -> Result<(), String> {
    set_dword(HKEY_CURRENT_USER, subkey, name, value.map(|b| if b { 1 } else { 0 }))
}

pub fn has_hklm_key(subkey: &str) -> bool {
    hklm_key_exists(subkey)
}

pub fn has_hklm_value(subkey: &str, name: &str) -> bool {
    let Ok(hkey) = open_key(HKEY_LOCAL_MACHINE, subkey, false) else {
        return false;
    };
    let wname = to_wide(name);
    let ok = unsafe { RegQueryValueExW(hkey, PCWSTR(wname.as_ptr()), None, None, None, None) };
    unsafe { let _ = RegCloseKey(hkey); }
    ok.is_ok()
}

pub fn read_hklm_string(subkey: &str, name: &str) -> Option<String> {
    get_hklm_string(subkey, name)
}

pub fn read_hklm_dword(subkey: &str, name: &str) -> Option<u32> {
    get_hklm_dword(subkey, name)
}

pub fn write_hklm_dword(subkey: &str, name: &str, value: u32) -> Result<(), String> {
    set_hklm_dword(subkey, name, value)
}

pub fn delete_hklm_value(subkey: &str, name: &str) -> Result<(), String> {
    set_dword(HKEY_LOCAL_MACHINE, subkey, name, None)
}

pub fn list_hklm_subkeys(subkey: &str) -> Vec<String> {
    enum_hklm_subkeys(subkey)
}

pub fn read_hklm_qword_or_bytes(subkey: &str, name: &str) -> Option<u64> {
    get_hklm_qword_or_binary(subkey, name)
}

pub fn export_hkcu_json() -> Result<String, String> {
    export_subkey_json(APP_KEY)
}

pub(crate) fn export_subkey_json(subkey: &str) -> Result<String, String> {
    use windows::Win32::System::Registry::RegEnumValueW;
    let wide = to_wide(subkey);
    let mut hkey = HKEY::default();
    let open_res =
        unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(wide.as_ptr()), 0, KEY_READ, &mut hkey) };
    if open_res == ERROR_FILE_NOT_FOUND {
        return Ok("{}".to_string());
    }
    if open_res.is_err() {
        return Err(format!("Registry open failed for {subkey}: {open_res:?}"));
    }
    let mut map = serde_json::Map::new();
    let mut name_buf = vec![0u16; 256];
    let mut data = vec![0u8; 4096];
    let mut index = 0u32;
    loop {
        let mut name_len = name_buf.len() as u32;
        let mut ty = 0u32;
        let mut data_len = data.len() as u32;
        let res = unsafe {
            RegEnumValueW(
                hkey,
                index,
                PWSTR(name_buf.as_mut_ptr()),
                &mut name_len,
                None,
                Some(&mut ty),
                Some(data.as_mut_ptr()),
                Some(&mut data_len),
            )
        };
        if res == ERROR_NO_MORE_ITEMS {
            break;
        }
        if res == ERROR_MORE_DATA {
            if (data_len as usize) > data.len() {
                data.resize(data_len as usize, 0);
            } else if name_buf.len() < 32_768 {
                name_buf.resize(name_buf.len() * 2, 0);
            } else {
                unsafe { let _ = RegCloseKey(hkey); }
                return Err(format!("Registry enum value exceeded buffer limit at index {index}"));
            }
            continue;
        }
        if res.is_err() {
            unsafe { let _ = RegCloseKey(hkey); }
            return Err(format!("Registry enum failed at index {index}: {res:?}"));
        }
        let name = String::from_utf16_lossy(&name_buf[..name_len as usize]);
        let reg_ty = REG_VALUE_TYPE(ty);
        if reg_ty == REG_SZ && data_len >= 2 {
            let u16_vals: Vec<u16> = data[..data_len as usize]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .take_while(|&c| c != 0)
                .collect();
            map.insert(
                name,
                serde_json::Value::String(String::from_utf16_lossy(&u16_vals)),
            );
        } else if reg_ty == REG_DWORD && data_len == 4 {
            let val = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
            map.insert(name, serde_json::Value::Number(val.into()));
        }
        index += 1;
    }
    unsafe { let _ = RegCloseKey(hkey); }
    serde_json::to_string_pretty(&serde_json::Value::Object(map))
        .map_err(|e| format!("JSON serialize failed: {e}"))
}

pub fn import_hkcu_json(json: &str) -> Result<(), String> {
    let val: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("Invalid settings JSON: {e}"))?;
    let obj = val
        .as_object()
        .ok_or_else(|| "Settings JSON must be an object".to_string())?;
    for (k, v) in obj {
        if !crate::maintenance::backup::is_choice(k) {
            continue;
        }
        if crate::features::auto_theme::config::is_status_key(k){continue}
        if crate::features::auto_theme::config::is_config_key(k){
            let raw=v.as_str().ok_or("Invalid automatic theme backup schedule")?;
            crate::features::auto_theme::settings::restore_backup(raw)?;
            continue
        }
        if let Some(s) = v.as_str() {
            set_string(HKEY_CURRENT_USER, APP_KEY, k, Some(s))?;
        } else if let Some(n) = v.as_u64() {
            if let Ok(dw) = u32::try_from(n) {
                set_dword(HKEY_CURRENT_USER, APP_KEY, k, Some(dw))?;
            }
        } else if let Some(b) = v.as_bool() {
            set_dword(HKEY_CURRENT_USER, APP_KEY, k, Some(if b { 1 } else { 0 }))?;
        }
    }
    Ok(())
}

pub fn get_string(root: HKEY, subkey: &str, name: &str) -> Option<String> {
    let hkey = open_key(root, subkey, false).ok()?;
    let wname = to_wide(name);
    let mut ty = REG_VALUE_TYPE::default();
    let mut size = 0u32;
    let ok = unsafe {
        RegQueryValueExW(hkey, PCWSTR(wname.as_ptr()), None, Some(&mut ty), None, Some(&mut size))
    };
    if ok.is_err() || size < 2 || ty != REG_SZ {
        unsafe { let _ = RegCloseKey(hkey); }
        return None;
    }
    let mut buf = vec![0u16; (size as usize + 1) / 2];
    let ok2 = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(wname.as_ptr()),
            None,
            Some(&mut ty),
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut size),
        )
    };
    unsafe { let _ = RegCloseKey(hkey); }
    if ok2.is_err() {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..end]))
}

pub fn set_string(root: HKEY, subkey: &str, name: &str, value: Option<&str>) -> Result<(), String> {
    let hkey = open_key(root, subkey, true)?;
    let wname = to_wide(name);
    let res = unsafe {
        match value {
            Some(v) => {
                let wval = to_wide(v);
                let bytes = std::slice::from_raw_parts(
                    wval.as_ptr() as *const u8,
                    wval.len() * 2,
                );
                RegSetValueExW(hkey, PCWSTR(wname.as_ptr()), 0, REG_SZ, Some(bytes))
            }
            None => RegDeleteValueW(hkey, PCWSTR(wname.as_ptr())),
        }
    };
    unsafe { let _ = RegCloseKey(hkey); }
    if res.is_err() && (value.is_some() || res != ERROR_FILE_NOT_FOUND) {
        return Err(format!(
            "Failed to {} registry string {name}: {res:?}",
            if value.is_some() { "write" } else { "delete" }
        ));
    }
    Ok(())
}

pub fn get_dword(root: HKEY, subkey: &str, name: &str) -> Option<u32> {
    let hkey = open_key(root, subkey, false).ok()?;
    let wname = to_wide(name);
    let mut ty = REG_VALUE_TYPE::default();
    let mut val = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    let ok = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(wname.as_ptr()),
            None,
            Some(&mut ty),
            Some(&mut val as *mut u32 as *mut u8),
            Some(&mut size),
        )
    };
    unsafe { let _ = RegCloseKey(hkey); }
    if ok.is_ok() && ty == REG_DWORD {
        Some(val)
    } else {
        None
    }
}

pub fn set_dword(root: HKEY, subkey: &str, name: &str, value: Option<u32>) -> Result<(), String> {
    let hkey = open_key(root, subkey, true)?;
    let wname = to_wide(name);
    let res = unsafe {
        match value {
            Some(v) => {
                let bytes = v.to_le_bytes();
                RegSetValueExW(hkey, PCWSTR(wname.as_ptr()), 0, REG_DWORD, Some(&bytes))
            }
            None => RegDeleteValueW(hkey, PCWSTR(wname.as_ptr())),
        }
    };
    unsafe { let _ = RegCloseKey(hkey); }
    if res.is_err() && (value.is_some() || res != ERROR_FILE_NOT_FOUND) {
        return Err(format!(
            "Failed to {} registry DWORD {name}: {res:?}",
            if value.is_some() { "write" } else { "delete" }
        ));
    }
    Ok(())
}

/// Enumerates subkeys under an HKLM registry key (used for Display adapter inventory).
pub fn enum_hklm_subkeys(subkey: &str) -> Vec<String> {
    use windows::Win32::System::Registry::RegEnumKeyExW;
    let Ok(hkey) = open_key(HKEY_LOCAL_MACHINE, subkey, false) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    let mut index = 0u32;
    loop {
        let mut buf = [0u16; 256];
        let mut len = buf.len() as u32;
        let res = unsafe {
            RegEnumKeyExW(hkey, index, PWSTR(buf.as_mut_ptr()), &mut len, None, PWSTR::null(), None, None)
        };
        if res.is_err() {
            break;
        }
        names.push(String::from_utf16_lossy(&buf[..len as usize]));
        index += 1;
    }
    unsafe { let _ = RegCloseKey(hkey); }
    names
}

pub fn get_hklm_qword_or_binary(subkey: &str, name: &str) -> Option<u64> {
    use windows::Win32::System::Registry::{REG_BINARY, REG_QWORD};
    let hkey = open_key(HKEY_LOCAL_MACHINE, subkey, false).ok()?;
    let wname = to_wide(name);
    let mut ty = REG_VALUE_TYPE::default();
    let mut buf = [0u8; 8];
    let mut size = buf.len() as u32;
    let ok = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(wname.as_ptr()),
            None,
            Some(&mut ty),
            Some(buf.as_mut_ptr()),
            Some(&mut size),
        )
    };
    unsafe { let _ = RegCloseKey(hkey); }
    if ok.is_err() {
        return None;
    }
    if (ty == REG_QWORD || ty == REG_BINARY) && size == 8 {
        Some(u64::from_le_bytes(buf))
    } else if ty == REG_DWORD && size == 4 {
        Some(u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as u64)
    } else {
        None
    }
}
