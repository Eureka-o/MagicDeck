//! Light/dark mouse cursor scheme switching adapted from SolarSwitch v1.0.1
//! (MIT 0485897df21e01a13334a5274c844890be425dee; copyright 2026 Eureka-o).
//! See SOLARSWITCH-LICENSE.txt.
use std::collections::{HashMap, HashSet};

use crate::app::auto_theme::ThemeTarget;

pub const CURSOR_VALUE_NAMES: [&str; 17] = [
    "Arrow",
    "Help",
    "AppStarting",
    "Wait",
    "Crosshair",
    "IBeam",
    "NWPen",
    "No",
    "SizeNS",
    "SizeWE",
    "SizeNWSE",
    "SizeNESW",
    "SizeAll",
    "UpArrow",
    "Hand",
    "Pin",
    "Person",
];

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CursorConfig {
    pub enabled: bool,
    pub light_scheme: String,
    pub dark_scheme: String,
}

impl CursorConfig {
    pub fn scheme_for(&self, target: ThemeTarget) -> &str {
        match target {
            ThemeTarget::Light => self.light_scheme.trim(),
            ThemeTarget::Dark => self.dark_scheme.trim(),
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CursorSchemeList {
    pub custom: Vec<String>,
    pub system: Vec<String>,
}

impl CursorSchemeList {
    pub fn all(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.custom.len() + self.system.len());
        out.extend(self.custom.iter().cloned());
        out.extend(self.system.iter().cloned());
        out
    }
}

pub fn parse_cursor_scheme_entries(raw_csv: &str) -> Option<HashMap<String, String>> {
    if raw_csv.trim().is_empty() {
        return None;
    }
    let parts: Vec<&str> = raw_csv.split(',').collect();
    if parts.len() < CURSOR_VALUE_NAMES.len() {
        return None;
    }
    let mut map = HashMap::with_capacity(CURSOR_VALUE_NAMES.len());
    for (idx, name) in CURSOR_VALUE_NAMES.iter().enumerate() {
        map.insert((*name).to_ascii_lowercase(), parts[idx].trim().to_string());
    }
    Some(map)
}

pub fn build_cursor_scheme_list(
    hkcu_entries: Vec<(String, String)>,
    hklm_entries: Vec<(String, String)>,
) -> CursorSchemeList {
    let mut seen = HashSet::new();
    let mut custom = Vec::new();
    for (name, val) in hkcu_entries {
        let trimmed = name.trim();
        if trimmed.is_empty() || parse_cursor_scheme_entries(&val).is_none() {
            continue;
        }
        if seen.insert(trimmed.to_ascii_lowercase()) {
            custom.push(trimmed.to_string());
        }
    }
    custom.sort_by(|a, b| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()));

    let mut system = Vec::new();
    for (name, val) in hklm_entries {
        let trimmed = name.trim();
        if trimmed.is_empty() || parse_cursor_scheme_entries(&val).is_none() {
            continue;
        }
        if seen.insert(trimmed.to_ascii_lowercase()) {
            system.push(trimmed.to_string());
        }
    }
    system.sort_by(|a, b| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()));

    CursorSchemeList { custom, system }
}

pub fn should_check_cursor_sync(
    switch_cursors: bool,
    expected_scheme: &str,
    scheme_available: bool,
) -> bool {
    switch_cursors && !expected_scheme.trim().is_empty() && scheme_available
}

#[cfg(windows)]
mod native {
    use super::*;
    use crate::native::{registry, win32};
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegEnumValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
        HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD,
        REG_EXPAND_SZ, REG_SZ,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SystemParametersInfoW, SPIF_SENDCHANGE, SPIF_UPDATEINIFILE, SPI_SETCURSORS,
    };

    const CURSORS_SUBKEY: &str = r"Control Panel\Cursors";
    const CURSOR_SCHEMES_SUBKEY: &str = r"Control Panel\Cursors\Schemes";
    const HKLM_CURSOR_SCHEMES_SUBKEY: &str =
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\Control Panel\Cursors\Schemes";

    const KEY_CURSOR_ENABLED: &str = "AutoTheme.CursorEnabled";
    const KEY_LIGHT_CURSOR: &str = "AutoTheme.LightCursorScheme";
    const KEY_DARK_CURSOR: &str = "AutoTheme.DarkCursorScheme";

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    struct RegKey(HKEY);
    impl Drop for RegKey {
        fn drop(&mut self) {
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }

    fn open_key(root: HKEY, subkey: &str, access: u32) -> Option<RegKey> {
        let mut h: HKEY = null_mut();
        let rc = unsafe { RegOpenKeyExW(root, wide(subkey).as_ptr(), 0, access, &mut h) };
        (rc == ERROR_SUCCESS && !h.is_null()).then_some(RegKey(h))
    }

    fn read_reg_string(root: HKEY, subkey: &str, name: &str) -> Option<String> {
        let k = open_key(root, subkey, KEY_QUERY_VALUE)?;
        let name_w = wide(name);
        let mut ty = 0u32;
        let mut size = 0u32;
        let rc = unsafe { RegQueryValueExW(k.0, name_w.as_ptr(), null(), &mut ty, null_mut(), &mut size) };
        if rc != ERROR_SUCCESS || (ty != REG_SZ && ty != REG_EXPAND_SZ) || size < 2 {
            return None;
        }
        let mut buf = vec![0u16; (size as usize + 1) / 2];
        let rc = unsafe {
            RegQueryValueExW(
                k.0,
                name_w.as_ptr(),
                null(),
                &mut ty,
                buf.as_mut_ptr().cast(),
                &mut size,
            )
        };
        if rc != ERROR_SUCCESS {
            return None;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..end]))
    }

    fn write_reg_string(root: HKEY, subkey: &str, name: &str, value: &str) -> bool {
        let Some(k) = open_key(root, subkey, KEY_SET_VALUE) else {
            return false;
        };
        let name_w = wide(name);
        let val_w = wide(value);
        let byte_len = (val_w.len() * 2) as u32;
        let reg_ty = if value.contains('%') {
            REG_EXPAND_SZ
        } else {
            REG_SZ
        };
        unsafe {
            RegSetValueExW(
                k.0,
                name_w.as_ptr(),
                0,
                reg_ty,
                val_w.as_ptr().cast(),
                byte_len,
            ) == ERROR_SUCCESS
        }
    }

    fn write_reg_dword(root: HKEY, subkey: &str, name: &str, value: u32) -> bool {
        let Some(k) = open_key(root, subkey, KEY_SET_VALUE) else {
            return false;
        };
        let name_w = wide(name);
        let bytes = value.to_le_bytes();
        unsafe {
            RegSetValueExW(
                k.0,
                name_w.as_ptr(),
                0,
                REG_DWORD,
                bytes.as_ptr(),
                4,
            ) == ERROR_SUCCESS
        }
    }

    fn enum_string_values(root: HKEY, subkey: &str) -> Vec<(String, String)> {
        let Some(k) = open_key(root, subkey, KEY_QUERY_VALUE) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut idx = 0u32;
        let mut name_buf = vec![0u16; 256];
        let mut data_buf = vec![0u8; 4096];
        'outer: loop {
            let (name, val) = loop {
                let mut name_len = name_buf.len() as u32;
                let mut ty = 0u32;
                let mut data_len = data_buf.len() as u32;
                let rc = unsafe {
                    RegEnumValueW(
                        k.0,
                        idx,
                        name_buf.as_mut_ptr(),
                        &mut name_len,
                        null_mut(),
                        &mut ty,
                        data_buf.as_mut_ptr(),
                        &mut data_len,
                    )
                };
                if rc == ERROR_MORE_DATA {
                    if (data_len as usize) > data_buf.len() && data_len <= 1 << 20 {
                        data_buf.resize(data_len as usize, 0);
                        continue;
                    }
                    if name_buf.len() < 32_768 {
                        name_buf.resize(name_buf.len() * 2, 0);
                        continue;
                    }
                }
                idx += 1;
                if rc == ERROR_NO_MORE_ITEMS {
                    break 'outer;
                }
                if rc != ERROR_SUCCESS || (ty != REG_SZ && ty != REG_EXPAND_SZ) {
                    continue 'outer;
                }
                let name = String::from_utf16_lossy(&name_buf[..name_len as usize]);
                let units: Vec<u16> = data_buf[..data_len as usize]
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                let end = units.iter().position(|&c| c == 0).unwrap_or(units.len());
                let val = String::from_utf16_lossy(&units[..end]);
                break (name, val);
            };
            out.push((name, val));
        }
        out
    }

    fn lookup_cursor_scheme_source(scheme_name: &str) -> Option<(HashMap<String, String>, bool)> {
        let trimmed = scheme_name.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(raw) = read_reg_string(HKEY_CURRENT_USER, CURSOR_SCHEMES_SUBKEY, trimmed) {
            if let Some(map) = parse_cursor_scheme_entries(&raw) {
                return Some((map, false));
            }
        }
        if let Some(raw) = read_reg_string(HKEY_LOCAL_MACHINE, HKLM_CURSOR_SCHEMES_SUBKEY, trimmed)
        {
            if let Some(map) = parse_cursor_scheme_entries(&raw) {
                return Some((map, true));
            }
        }
        None
    }

    pub fn read_cursor_config() -> CursorConfig {
        CursorConfig {
            enabled: registry::read_hkcu_flag(registry::H_SUPER_KEY, KEY_CURSOR_ENABLED)
                .unwrap_or(false),
            light_scheme: registry::read_hkcu_string(registry::H_SUPER_KEY, KEY_LIGHT_CURSOR)
                .unwrap_or_default(),
            dark_scheme: registry::read_hkcu_string(registry::H_SUPER_KEY, KEY_DARK_CURSOR)
                .unwrap_or_default(),
        }
    }

    pub fn save_cursor_config(cfg: &CursorConfig) -> Result<(), String> {
        let light = cfg.light_scheme.trim();
        let dark = cfg.dark_scheme.trim();
        registry::write_hkcu_flag(registry::H_SUPER_KEY, KEY_CURSOR_ENABLED, Some(cfg.enabled))?;
        registry::write_hkcu_string(
            registry::H_SUPER_KEY,
            KEY_LIGHT_CURSOR,
            (!light.is_empty()).then_some(light),
        )?;
        registry::write_hkcu_string(
            registry::H_SUPER_KEY,
            KEY_DARK_CURSOR,
            (!dark.is_empty()).then_some(dark),
        )?;
        win32::signal_show_event("Local\\MagicDeckRefresh");
        Ok(())
    }

    pub fn disable_cursor_background() {
        let _ = registry::write_hkcu_flag(registry::H_SUPER_KEY, KEY_CURSOR_ENABLED, Some(false));
    }

    pub fn list_cursor_schemes() -> CursorSchemeList {
        build_cursor_scheme_list(
            enum_string_values(HKEY_CURRENT_USER, CURSOR_SCHEMES_SUBKEY),
            enum_string_values(HKEY_LOCAL_MACHINE, HKLM_CURSOR_SCHEMES_SUBKEY),
        )
    }

    pub fn current_cursor_scheme() -> Option<String> {
        read_reg_string(HKEY_CURRENT_USER, CURSORS_SUBKEY, "")
    }

    pub fn apply_cursor_scheme(scheme_name: &str) -> Result<HashMap<String, String>, String> {
        let trimmed = scheme_name.trim();
        if trimmed.is_empty() {
            return Err("Cursor scheme name is empty".into());
        }
        let (map, is_system_scheme) = lookup_cursor_scheme_source(trimmed)
            .ok_or_else(|| format!("Cursor scheme not found or invalid: {trimmed}"))?;
        if !write_reg_string(HKEY_CURRENT_USER, CURSORS_SUBKEY, "", trimmed) {
            return Err("Failed writing active cursor scheme name".into());
        }
        let _ = write_reg_dword(
            HKEY_CURRENT_USER,
            CURSORS_SUBKEY,
            "Scheme Source",
            if is_system_scheme { 1 } else { 2 },
        );
        for key_name in CURSOR_VALUE_NAMES {
            if let Some(val) = map.get(&key_name.to_ascii_lowercase()) {
                let _ = write_reg_string(HKEY_CURRENT_USER, CURSORS_SUBKEY, key_name, val);
            }
        }
        if read_reg_string(HKEY_CURRENT_USER, CURSORS_SUBKEY, "precisionhair").is_some() {
            if let Some(precision) = map.get("crosshair") {
                let _ = write_reg_string(
                    HKEY_CURRENT_USER,
                    CURSORS_SUBKEY,
                    "precisionhair",
                    precision,
                );
            }
        }
        unsafe {
            SystemParametersInfoW(
                SPI_SETCURSORS,
                0,
                null_mut(),
                SPIF_UPDATEINIFILE | SPIF_SENDCHANGE,
            );
        }
        Ok(map)
    }

    /// Applies the target cursor scheme only when enabled, configured, available,
    /// and different from the current active scheme.
    pub fn sync_cursor_for_target(target: ThemeTarget, cfg: &CursorConfig) -> bool {
        let expected = cfg.scheme_for(target);
        if !cfg.enabled || expected.is_empty() {
            return false;
        }
        if current_cursor_scheme()
            .as_deref()
            .is_some_and(|cur| cur.trim().eq_ignore_ascii_case(expected))
        {
            return false;
        }
        let available = lookup_cursor_scheme_source(expected).is_some();
        if !should_check_cursor_sync(cfg.enabled, expected, available) {
            return false;
        }
        match apply_cursor_scheme(expected) {
            Ok(_) => {
                crate::maintenance::logger::info(&format!(
                    "Auto-theme applied cursor scheme for {target:?}: {expected}"
                ));
                true
            }
            Err(e) => {
                crate::maintenance::logger::info(&format!(
                    "Auto-theme cursor switch skipped ({expected}): {e}"
                ));
                false
            }
        }
    }
}

#[cfg(windows)]
pub use native::{
    apply_cursor_scheme, current_cursor_scheme, disable_cursor_background, list_cursor_schemes,
    read_cursor_config, save_cursor_config, sync_cursor_for_target,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_scheme_parsing_checks_17_entries() {
        assert!(parse_cursor_scheme_entries("a,b,c").is_none());
        let seventeen = (0..17)
            .map(|i| format!("C:\\c{i}.cur"))
            .collect::<Vec<_>>()
            .join(",");
        let parsed = parse_cursor_scheme_entries(&seventeen).unwrap();
        assert_eq!(parsed.len(), 17);
        assert_eq!(parsed.get("pin").unwrap(), "C:\\c15.cur");
        assert_eq!(parsed.get("person").unwrap(), "C:\\c16.cur");
    }

    #[test]
    fn cursor_sync_skips_disabled_empty_or_missing_schemes() {
        assert!(!should_check_cursor_sync(false, "SomeScheme", true));
        assert!(!should_check_cursor_sync(true, "", true));
        assert!(!should_check_cursor_sync(true, "   ", true));
        assert!(!should_check_cursor_sync(true, "MissingScheme", false));
        assert!(should_check_cursor_sync(true, "Windows Default", true));
    }

    #[test]
    fn cursor_scheme_list_dedupes_hkcu_first_and_keeps_17_or_18_entries() {
        let valid_17 = (0..17)
            .map(|i| format!("c:\\{i}.cur"))
            .collect::<Vec<_>>()
            .join(",");
        let valid_18 = format!("{valid_17},@main.cpl,-1020");
        let list = build_cursor_scheme_list(
            vec![
                ("W11 Dark".to_string(), valid_17.clone()),
                ("Broken".to_string(), "a.cur,b.cur".to_string()),
                ("Windows Aero".to_string(), valid_17),
            ],
            vec![
                ("windows aero".to_string(), valid_18.clone()),
                ("Windows Black".to_string(), valid_18),
            ],
        );
        assert_eq!(list.custom, vec!["W11 Dark", "Windows Aero"]);
        assert_eq!(list.system, vec!["Windows Black"]);
    }
}
