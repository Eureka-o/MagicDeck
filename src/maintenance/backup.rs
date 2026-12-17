use crate::native::registry;
use std::collections::BTreeMap;
use std::path::PathBuf;

const HEADER: &str = "# MagicDeck settings";
const LEGACY_HEADER: &str = "# H-Super settings";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackupValue {
    Int(i64),
    Str(String),
}

/// Values that describe the hardware's last state or the setup, not a user choice.
pub fn is_choice(name: &str) -> bool {
    !name.starts_with("Setup.")
        && !name.starts_with("Lid.")
        && !name.starts_with("Awake.Remote")
        && !matches!(
            name,
            "Awake.Until"
                | "Awake.Minutes"
                | "Light.Current"
                | "Light.Emulated"
                | "Light.ThemeOverride"
                | "Light.SchedulePausedWindow"
                | "Charge.Current"
                | "Charge.Once"
                | "Charge.OnceSawCharger"
                | "Power.PreDcSchemeGuid"
                | "Power.PreDcOverlay"
                | "Power.AutoSaverActive"
                | "Power.AutoSaverPrevTurbo"
                | "Power.AutoSaverPrevBrightness"
                | "Display.PreDcHz"
        )
}

pub fn write_text(values: &BTreeMap<String, BackupValue>) -> String {
    let mut lines = vec![HEADER.to_string()];
    for (name, val) in values {
        if !is_choice(name) {
            continue;
        }
        match val {
            BackupValue::Int(n) => lines.push(format!("{name} = {n}")),
            BackupValue::Str(s) if !s.contains('\n') && !s.contains('\r') => {
                lines.push(format!("{name} = \"{s}\""));
            }
            _ => {}
        }
    }
    lines.join("\r\n") + "\r\n"
}

pub fn read_text(content: &str) -> Option<BTreeMap<String, BackupValue>> {
    let mut lines = content.lines().map(str::trim);
    let first = lines.next()?;
    if first != HEADER && first != LEGACY_HEADER {
        return None;
    }
    let mut out = BTreeMap::new();
    for line in lines {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((name, raw_val)) = line.split_once(" = ") else {
            continue;
        };
        if !is_choice(name) {
            continue;
        }
        if raw_val.starts_with('"') && raw_val.ends_with('"') && raw_val.len() >= 2 {
            out.insert(
                name.to_string(),
                BackupValue::Str(raw_val[1..raw_val.len() - 1].to_string()),
            );
        } else if let Ok(n) = raw_val.parse::<i64>() {
            out.insert(name.to_string(), BackupValue::Int(n));
        }
    }
    Some(out)
}

pub fn app_backups_dir() -> PathBuf {
    let primary = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(crate::maintenance::installer::install_dir)
        .join("Backups");
    if std::fs::create_dir_all(&primary).is_ok() {
        return primary;
    }
    let fallback = std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir())
        .join("MagicDeck")
        .join("Backups");
    let _ = std::fs::create_dir_all(&fallback);
    fallback
}

pub fn default_backup_path() -> PathBuf {
    app_backups_dir().join("H-Super settings.txt")
}

pub fn export_default() -> Result<PathBuf, String> {
    let path = default_backup_path();
    export_to(&path)?;
    Ok(path)
}

pub fn export_to(path: &std::path::Path) -> Result<(), String> {
    let json_raw = registry::export_hkcu_json()?;
    let parsed: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&json_raw).map_err(|e| e.to_string())?;
    let mut map = BTreeMap::new();
    for (k, v) in parsed {
        if let Some(n) = v.as_i64() {
            map.insert(k, BackupValue::Int(n));
        } else if let Some(s) = v.as_str() {
            map.insert(k, BackupValue::Str(s.to_string()));
        }
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(path, write_text(&map)).map_err(|e| e.to_string())
}

pub fn import_default() -> Result<usize, String> {
    import_from(&default_backup_path())
}

pub fn import_from(path: &std::path::Path) -> Result<usize, String> {
    let content = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let values = read_text(&content)
        .ok_or_else(|| "This file isn't an H-Super settings backup.".to_string())?;
    let count = values.len();
    for (name, val) in values {
        match val {
            BackupValue::Int(n) => {
                let _ = registry::write_hkcu_dword(registry::H_SUPER_KEY, &name, Some(n as u32));
            }
            BackupValue::Str(s) => {
                let _ = registry::write_hkcu_string(registry::H_SUPER_KEY, &name, Some(&s));
            }
        }
    }
    let _ = registry::write_hkcu_flag(registry::H_SUPER_KEY, "Charge.Once", Some(false));
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_transient_and_hardware_keys() {
        assert!(is_choice("App.Theme"));
        assert!(is_choice("Charge.Chosen"));
        assert!(is_choice("Keys.F10"));
        assert!(!is_choice("Setup.Installed"));
        assert!(!is_choice("Lid.LastClosed"));
        assert!(!is_choice("Awake.Remote"));
        assert!(!is_choice("Awake.Until"));
        assert!(!is_choice("Light.Current"));
        assert!(!is_choice("Light.ThemeOverride"));
        assert!(!is_choice("Light.SchedulePausedWindow"));
        assert!(!is_choice("Charge.Current"));
        assert!(!is_choice("Charge.Once"));
    }

    #[test]
    fn roundtrips_backup_text_format() {
        let mut map = BTreeMap::new();
        map.insert("App.Theme".into(), BackupValue::Str("dark".into()));
        map.insert("Charge.Chosen".into(), BackupValue::Str("Home".into()));
        map.insert("Light.IdleSeconds".into(), BackupValue::Int(60));
        map.insert("Charge.Current".into(), BackupValue::Str("Home".into()));
        map.insert("Setup.Done".into(), BackupValue::Int(1));

        let txt = write_text(&map);
        assert!(txt.starts_with("# MagicDeck settings"));
        assert!(!txt.contains("Charge.Current"));
        assert!(!txt.contains("Setup.Done"));

        let parsed = read_text(&txt).expect("valid backup");
        assert_eq!(parsed.get("App.Theme"), Some(&BackupValue::Str("dark".into())));
        assert_eq!(parsed.get("Charge.Chosen"), Some(&BackupValue::Str("Home".into())));
        assert_eq!(parsed.get("Light.IdleSeconds"), Some(&BackupValue::Int(60)));
        assert_eq!(parsed.len(), 3);
    }

    #[test]
    fn rejects_non_backup_file() {
        assert!(read_text("random text").is_none());
        assert!(read_text("").is_none());
    }

    #[test]
    fn ignores_comments_blank_lines_and_skips_multiline_strings() {
        let mut map = BTreeMap::new();
        map.insert("App.Good".into(), BackupValue::Str("ok".into()));
        map.insert("App.Bad".into(), BackupValue::Str("line1\nline2".into()));
        map.insert("App.Zero".into(), BackupValue::Int(0));
        let txt = write_text(&map);
        assert!(txt.contains("App.Good = \"ok\""));
        assert!(!txt.contains("App.Bad"));
        assert!(txt.contains("App.Zero = 0"));

        let custom = "# H-Super settings\n\n# comment\nApp.Theme = \"light\"\nSetup.Skipped = 1\nBadLineWithoutEquals\nApp.Fps = 120\n";
        let parsed = read_text(custom).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed.get("App.Theme"), Some(&BackupValue::Str("light".into())));
        assert_eq!(parsed.get("App.Fps"), Some(&BackupValue::Int(120)));
    }
}
