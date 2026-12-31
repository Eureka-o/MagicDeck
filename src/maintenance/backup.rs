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
    let lower = name.to_ascii_lowercase();
    !crate::features::auto_theme::config::is_status_key(name)
        && lower != crate::features::auto_theme::notify::KEY_PENDING_ACTION.to_ascii_lowercase()
        && lower != crate::features::auto_theme::notify::KEY_TOAST_ACTIVE.to_ascii_lowercase()
        && !lower.starts_with("setup.")
        && !lower.starts_with("oemtakeover.")
        && !lower.starts_with("lid.")
        && !lower.starts_with("awake.remote")
        && !matches!(
            lower.as_str(),
            "gamemode.livestatus"
                | "gamemode.recoveryjournal"
                | "performance.lasthuntercommand"
                | "performance.hunterrevision"
                | "app.pendingpage"
                | "app.firstrundone"
                | "charge.oncepending"
                | "awake.liveactive"
                | "awake.until"
                | "awake.minutes"
                | "light.current"
                | "light.emulated"
                | "light.themeoverride"
                | "light.schedulepausedwindow"
                | "charge.current"
                | "charge.once"
                | "charge.oncesawcharger"
                | "charge.onceprevid"
                | "charge.onceprevchosen"
                | "popupblocker.pendingpick"
                | "power.predcschemeguid"
                | "power.predcoverlay"
                | "power.autosaveractive"
                | "power.autosaverprevturbo"
                | "power.autosaverprevbrightness"
                | "display.predchz"
                | "gamemode.savedxboxbaseline"
        )
}

pub fn write_text(values: &BTreeMap<String, BackupValue>) -> String {
    let mut lines = vec![HEADER.to_string()];
    for (name, val) in values {
        if !is_choice(name) {
            continue;
        }
        if crate::features::auto_theme::config::is_config_key(name){
            if let BackupValue::Str(raw)=val{
                if let Some(record)=crate::features::auto_theme::config::Record::decode(raw){
                    lines.push(format!("{name} = \"{}\"",record.backup_projection().encode()));
                }
            }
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

pub(crate) fn restore_auto_theme_value(value:&BackupValue)->Result<(),String>{
    match value {
        BackupValue::Str(raw)=>crate::features::auto_theme::settings::restore_backup(raw),
        BackupValue::Int(_)=>Err("Invalid automatic theme backup schedule".into()),
    }
}
pub fn import_from(path: &std::path::Path) -> Result<usize, String> {
    let content = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let values = read_text(&content)
        .ok_or_else(|| "This file isn't an H-Super settings backup.".to_string())?;
    let mut written = 0usize;
    let mut failed = Vec::new();
    let mut theme_errors = Vec::new();
    for (name, val) in values {
        if crate::features::auto_theme::config::is_config_key(&name) {
            match restore_auto_theme_value(&val) {
                Ok(()) => written += 1,
                Err(e) => theme_errors.push(e),
            }
            continue;
        }
        let res = match val {
            BackupValue::Int(n) => match u32::try_from(n) {
                Ok(v) => registry::write_hkcu_dword(registry::H_SUPER_KEY, &name, Some(v)),
                Err(_) => Err(format!("Integer value {n} out of range for DWORD")),
            },
            BackupValue::Str(s) => {
                registry::write_hkcu_string(registry::H_SUPER_KEY, &name, Some(&s))
            }
        };
        match res {
            Ok(()) => written += 1,
            Err(e) => failed.push(format!("{name}: {e}")),
        }
    }
    if let Err(e) = registry::write_hkcu_flag(registry::H_SUPER_KEY, "Charge.Once", Some(false)) {
        failed.push(format!("Charge.Once: {e}"));
    }
    if failed.is_empty() && theme_errors.is_empty() {
        Ok(written)
    } else {
        crate::reactor::notify_refresh();
        let mut parts = Vec::new();
        if !failed.is_empty() {
            parts.push(format!("failed keys: {}", failed.join("; ")));
        }
        if !theme_errors.is_empty() {
            parts.push(format!(
                "automatic theme restore failed: {}",
                theme_errors.join("; ")
            ));
        }
        Err(format!(
            "Imported {written} setting(s), with errors ({})",
            parts.join(" | ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_transient_and_hardware_keys() {
        assert!(!is_choice("AutoTheme.StatusV1"));
        assert!(!is_choice("autotheme.statusv1"));
        assert!(!is_choice("AutoTheme.ToastActive"));
        assert!(!is_choice("autotheme.toastactive"));
        assert!(is_choice("AutoTheme.ConfigV2"));
        assert!(is_choice("App.Theme"));
        assert!(is_choice("Charge.Chosen"));
        assert!(is_choice("Keys.F10"));
        assert!(!is_choice("Setup.Installed"));
        assert!(!is_choice("OemTakeover.State"));
        assert!(!is_choice("OemTakeover.Backup"));
        assert!(!is_choice("GameMode.LiveStatus"));
        assert!(!is_choice("GameMode.RecoveryJournal"));
        assert!(!is_choice("App.PendingPage"));
        assert!(!is_choice("App.FirstRunDone"));
        assert!(!is_choice("Charge.OncePending"));
        assert!(!is_choice("Awake.LiveActive"));
        assert!(!is_choice("Lid.LastClosed"));
        assert!(!is_choice("Awake.Remote"));
        assert!(!is_choice("Awake.Until"));
        assert!(!is_choice("Light.Current"));
        assert!(!is_choice("Light.ThemeOverride"));
        assert!(!is_choice("Light.SchedulePausedWindow"));
        assert!(!is_choice("Charge.Current"));
        assert!(!is_choice("Charge.Once"));
        assert!(!is_choice("setup.done"));
        assert!(!is_choice("CHARGE.ONCE"));
        assert!(!is_choice("GameMode.SavedXboxBaseline"));
        assert!(!is_choice("gamemode.savedxboxbaseline"));
    }

    #[test]
    fn registry_export_retries_the_same_index_after_more_data() {
        use windows::core::PCWSTR;
        use windows::Win32::System::Registry::{RegDeleteKeyW, HKEY_CURRENT_USER};

        struct TestKey(String);
        impl Drop for TestKey {
            fn drop(&mut self) {
                let key: Vec<_> = self.0.encode_utf16().chain(Some(0)).collect();
                unsafe { let _ = RegDeleteKeyW(HKEY_CURRENT_USER, PCWSTR(key.as_ptr())); }
            }
        }

        // Exercise the real RegEnumValueW retry path without touching app settings.
        let key = TestKey(format!(
            r"Software\MagicDeckBackupTest-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let value = "游戏窗口🎮".repeat(1500);
        registry::write_hkcu_string(&key.0, "AppProfiles.Rules", Some(&value)).unwrap();
        registry::write_hkcu_dword(&key.0, "App.Test", Some(42)).unwrap();
        let json = registry::export_subkey_json(&key.0).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["AppProfiles.Rules"].as_str(), Some(value.as_str()));
        assert_eq!(parsed["App.Test"], 42);
    }

    #[test]
    fn roundtrips_large_string_value_over_4096_bytes() {
        let large_rules = format!(
            "[{}]",
            (0..220)
                .map(|i| format!("{{\"exe\":\"game_{i}.exe\",\"mode\":\"performance\"}}"))
                .collect::<Vec<_>>()
                .join(",")
        );
        assert!(large_rules.len() > 5000);
        let mut map = BTreeMap::new();
        map.insert("AppProfiles.Rules".into(), BackupValue::Str(large_rules.clone()));
        map.insert("App.Theme".into(), BackupValue::Str("dark".into()));
        let txt = write_text(&map);
        let parsed = read_text(&txt).expect("valid backup");
        assert_eq!(parsed.get("AppProfiles.Rules"), Some(&BackupValue::Str(large_rules)));
        assert_eq!(parsed.get("App.Theme"), Some(&BackupValue::Str("dark".into())));
        assert_eq!(parsed.len(), 2);
    }

    #[test]
    fn auto_theme_backup_saves_only_schedule_choices(){
        use crate::app::auto_theme::{AutoThemeConfig,Strategy};
        use crate::features::auto_theme::config::{Record,Permission};
        let record=Record{config:AutoThemeConfig{enabled:true,strategy:Strategy::SunEvents,light_minute:500,dark_minute:1200},revision:7,enable_epoch:2,permission:Permission::Allowed};
        let mut values=BTreeMap::new();
        values.insert("AutoTheme.ConfigV2".into(),BackupValue::Str(record.encode()));
        values.insert("autotheme.STATUSV1".into(),BackupValue::Str("runtime".into()));
        values.insert("App.Theme".into(),BackupValue::Str("dark".into()));
        let parsed=read_text(&write_text(&values)).unwrap();
        assert_eq!(parsed.len(),2);
        let BackupValue::Str(raw)=parsed.get("AutoTheme.ConfigV2").unwrap() else{panic!("missing schedule")};
        let saved=Record::decode(raw).unwrap();
        assert_eq!(saved,record.backup_projection());assert!(!saved.config.enabled);
        assert_eq!(saved.permission,Permission::NotRequested);
        assert_eq!(parsed.get("App.Theme"),Some(&BackupValue::Str("dark".into())));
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

    #[test]
    fn roundtrips_named_custom_charge_profile() {
        let mut map = BTreeMap::new();
        map.insert("Charge.CustomProfileId".into(), BackupValue::Str("custom_1".into()));
        map.insert("Charge.CustomProfileName".into(), BackupValue::Str("工位常插电".into()));
        map.insert("Charge.CustomStart".into(), BackupValue::Int(50));
        map.insert("Charge.CustomEnd".into(), BackupValue::Int(80));
        map.insert("Charge.SelectedId".into(), BackupValue::Str("custom_1".into()));
        map.insert("Charge.Chosen".into(), BackupValue::Str("Custom:50-80".into()));
        let parsed = read_text(&write_text(&map)).expect("valid backup");
        assert_eq!(parsed.get("Charge.CustomProfileName"), Some(&BackupValue::Str("工位常插电".into())));
        assert_eq!(parsed.get("Charge.CustomStart"), Some(&BackupValue::Int(50)));
        assert_eq!(parsed.get("Charge.CustomEnd"), Some(&BackupValue::Int(80)));
        assert_eq!(parsed.get("Charge.SelectedId"), Some(&BackupValue::Str("custom_1".into())));
    }
}
