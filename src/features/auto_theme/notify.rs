//! Pre-switch and manual-change Windows toast notifications with action buttons
//! reusing MagicDeck's single tray host and autostart. Adapted from SolarSwitch
//! v1.0.1 (MIT 0485897df21e01a13334a5274c844890be425dee; copyright 2026 Eureka-o).
//! See SOLARSWITCH-LICENSE.txt.
use crate::app::auto_theme::ThemeTarget;

pub const PROTOCOL_SCHEME: &str = "magicdeck-theme";
pub const DEFAULT_NOTIFY_MINUTES_BEFORE: u16 = 5;
pub const KEY_PENDING_ACTION: &str = "AutoTheme.PendingAction";
pub const KEY_TOAST_ACTIVE: &str = "AutoTheme.ToastActive";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NotifyConfig {
    pub pre_switch_enabled: bool,
    pub minutes_before: u16,
    pub manual_change_enabled: bool,
}

impl Default for NotifyConfig {
    fn default() -> Self {
        Self {
            pre_switch_enabled: true,
            minutes_before: DEFAULT_NOTIFY_MINUTES_BEFORE,
            manual_change_enabled: true,
        }
    }
}

impl NotifyConfig {
    pub fn clamped_minutes(self) -> u16 {
        self.minutes_before.clamp(1, 60)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToastAction {
    SwitchNow,
    PostponeMinutes(u16),
    SkipCurrent,
    RestoreAuto,
}

impl ToastAction {
    pub fn encode(self) -> String {
        match self {
            Self::SwitchNow => "switch-now".into(),
            Self::PostponeMinutes(m) => format!("postpone:{}", m.clamp(1, 240)),
            Self::SkipCurrent => "skip".into(),
            Self::RestoreAuto => "restore-auto".into(),
        }
    }
}

/// Strips `magicdeck-theme://` case-insensitively.
pub fn strip_protocol_prefix(raw: &str) -> Option<&str> {
    let prefix_len = PROTOCOL_SCHEME.len() + 3;
    let prefix = raw.get(..prefix_len)?;
    prefix
        .strip_suffix("://")
        .is_some_and(|s| s.eq_ignore_ascii_case(PROTOCOL_SCHEME))
        .then(|| raw.get(prefix_len..))
        .flatten()
}

pub fn parse_action(raw: &str) -> Option<ToastAction> {
    let trimmed = raw.trim();
    let body = strip_protocol_prefix(trimmed).unwrap_or(trimmed);
    let body = body.trim_matches('/');
    let lower = body.to_ascii_lowercase();
    if lower == "switch-now" || lower == "switch_now" {
        Some(ToastAction::SwitchNow)
    } else if lower == "skip" {
        Some(ToastAction::SkipCurrent)
    } else if lower == "restore-auto" || lower == "restore_auto" {
        Some(ToastAction::RestoreAuto)
    } else if lower == "postpone" {
        Some(ToastAction::PostponeMinutes(60))
    } else if let Some(rest) = lower
        .strip_prefix("postpone?min=")
        .or_else(|| lower.strip_prefix("postpone:"))
    {
        let mins = rest.trim().parse::<u16>().ok()?;
        Some(ToastAction::PostponeMinutes(mins.clamp(1, 240)))
    } else {
        None
    }
}

/// A toast or a page button belongs to the displayed switch, even when the
/// tray has to wait for a location fix before it can process the click.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ActionTarget {
    pub revision: u64,
    pub at_ms: i64,
}

impl ActionTarget {
    fn query(self) -> String {
        format!("?at={}&rev={}", self.at_ms, self.revision)
    }
}

pub fn parse_request(raw: &str) -> Option<(ToastAction, Option<ActionTarget>)> {
    let raw = raw.trim().trim_end_matches('/');
    let Some((action, query)) = raw.split_once("?at=") else {
        return Some((parse_action(raw)?, None));
    };
    let (at, revision) = query.split_once("&rev=")?;
    let at_ms = at.parse::<i64>().ok()?;
    if at_ms <= 0 {
        return None;
    }
    let target = ActionTarget { revision: revision.parse().ok()?, at_ms };
    Some((parse_action(action)?, Some(target)))
}

fn pending_action(raw: &str, now: i64, current_start: i64, expected: ActionTarget) -> Option<ToastAction> {
    let (created, request) = raw.split_once(':')?;
    let created = created.parse::<i64>().ok()?;
    // Don't replay old clicks after a restart or a long lock. A normal bounded
    // location fix takes at most twelve seconds.
    if !(0..=30_000).contains(&now.checked_sub(created)?) {
        return None;
    }
    let (action, target) = parse_request(request)?;
    if let Some(target) = target {
        if now >= target.at_ms || target.revision != expected.revision
            || target.at_ms.abs_diff(expected.at_ms) >= 60_000 {
            return None;
        }
    } else if created < current_start {
        // Older versions only recorded the time of the click.
        return None;
    }
    Some(action)
}

pub fn escape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

pub fn base64_encode(bytes: &[u8]) -> String {
    const LUT: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((bytes.len() + 2) / 3 * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(LUT[((n >> 18) & 0x3F) as usize] as char);
        out.push(LUT[((n >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            LUT[((n >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            LUT[(n & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

pub fn format_pre_switch_text(
    lang: &str,
    next_theme: ThemeTarget,
    hhmm: &str,
    minutes_remaining: u16,
    with_cursors: bool,
) -> (String, String, &'static str, &'static str, &'static str) {
    let mins = minutes_remaining.max(1);
    match lang {
        "zh" => {
            let label = match next_theme {
                ThemeTarget::Dark => "深色模式",
                ThemeTarget::Light => "浅色模式",
            };
            let title = format!("即将切换为{label}");
            let body = if with_cursors {
                format!("将在 {hhmm}（{mins} 分钟后）自动切换系统主题与鼠标指针。")
            } else {
                format!("将在 {hhmm}（{mins} 分钟后）自动切换系统主题。")
            };
            (title, body, "立即切换", "推迟 1 小时", "跳过本次")
        }
        "ru" => {
            let label = match next_theme {
                ThemeTarget::Dark => "тёмную тему",
                ThemeTarget::Light => "светлую тему",
            };
            let title = format!("Скоро переключение на {label}");
            let body = if with_cursors {
                format!("В {hhmm} (через {mins} мин) тема и курсор обновятся автоматически.")
            } else {
                format!("В {hhmm} (через {mins} мин) тема Windows обновится автоматически.")
            };
            (title, body, "Переключить сейчас", "Отложить на 1 ч", "Пропустить")
        }
        _ => {
            let label = match next_theme {
                ThemeTarget::Dark => "dark mode",
                ThemeTarget::Light => "light mode",
            };
            let title = format!("Switching to {label} soon");
            let body = if with_cursors {
                format!("Theme and mouse cursors will switch automatically at {hhmm} (in {mins} min).")
            } else {
                format!("Windows theme will switch automatically at {hhmm} (in {mins} min).")
            };
            (title, body, "Switch now", "Postpone 1h", "Skip once")
        }
    }
}

pub fn format_manual_change_text(
    lang: &str,
    applied_theme: ThemeTarget,
    next_hhmm: &str,
) -> (String, String, &'static str) {
    match lang {
        "zh" => {
            let label = match applied_theme {
                ThemeTarget::Dark => "深色模式",
                ThemeTarget::Light => "浅色模式",
            };
            let title = format!("检测到已手动切换为{label}");
            let body = format!("已保留当前手动设置，将在下次切换（{next_hhmm}）时恢复自动切换。");
            (title, body, "恢复自动切换")
        }
        "ru" => {
            let label = match applied_theme {
                ThemeTarget::Dark => "тёмную тему",
                ThemeTarget::Light => "светлую тему",
            };
            let title = format!("Обнаружено ручное переключение на {label}");
            let body = format!("Ручная настройка сохранена до следующего переключения ({next_hhmm}).");
            (title, body, "Вернуть авто")
        }
        _ => {
            let label = match applied_theme {
                ThemeTarget::Dark => "dark mode",
                ThemeTarget::Light => "light mode",
            };
            let title = format!("Detected manual switch to {label}");
            let body = format!("Keeping your manual choice until the next scheduled switch ({next_hhmm}).");
            (title, body, "Resume auto")
        }
    }
}

pub fn should_fire_pre_switch(
    notify_enabled: bool,
    minutes_before: u16,
    now_utc_ms: i64,
    next_boundary_ms: i64,
    already_notified_boundary: Option<i64>,
    skipped_boundary: Option<i64>,
    postponed_until_ms: Option<i64>,
) -> Option<u16> {
    if !notify_enabled || next_boundary_ms <= now_utc_ms {
        return None;
    }
    if already_notified_boundary == Some(next_boundary_ms)
        || skipped_boundary == Some(next_boundary_ms)
    {
        return None;
    }
    if postponed_until_ms.is_some_and(|until| now_utc_ms < until) {
        return None;
    }
    let lead_ms = i64::from(minutes_before.clamp(1, 60)) * 60_000;
    let remaining_ms = next_boundary_ms - now_utc_ms;
    if remaining_ms <= lead_ms && remaining_ms > 5_000 {
        let mins = ((remaining_ms + 59_999) / 60_000).clamp(1, 60) as u16;
        Some(mins)
    } else {
        None
    }
}

pub fn pre_switch_notify_at_ms(next_boundary_ms: i64, minutes_before: u16) -> i64 {
    next_boundary_ms.saturating_sub(i64::from(minutes_before.clamp(1, 60)) * 60_000)
}

#[cfg(windows)]
mod native {
    use super::*;
    use crate::native::{registry, win32};
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, Ordering};

    const APP_ID: &str = "MagicDeck.AutoTheme";
    const TOAST_GROUP: &str = "magicdeck-auto-theme";
    const TOAST_PRE_TAG: &str = "pre-switch";
    const TOAST_MANUAL_TAG: &str = "manual-change";
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    static TOAST_POSSIBLY_ACTIVE: AtomicBool = AtomicBool::new(false);

    const KEY_PRE_NOTIFY: &str = "AutoTheme.PreSwitchNotify";
    const KEY_NOTIFY_MINUTES: &str = "AutoTheme.NotifyMinutesBefore";
    const KEY_MANUAL_NOTIFY: &str = "AutoTheme.ManualChangeNotify";

    pub fn has_potentially_active_toasts() -> bool {
        TOAST_POSSIBLY_ACTIVE.load(Ordering::Relaxed)
            || registry::read_hkcu_flag(registry::H_SUPER_KEY, KEY_TOAST_ACTIVE).unwrap_or(false)
    }

    pub fn read_notify_config() -> NotifyConfig {
        let def = NotifyConfig::default();
        NotifyConfig {
            pre_switch_enabled: registry::read_hkcu_flag(registry::H_SUPER_KEY, KEY_PRE_NOTIFY)
                .unwrap_or(def.pre_switch_enabled),
            minutes_before: registry::read_hkcu_dword(registry::H_SUPER_KEY, KEY_NOTIFY_MINUTES)
                .map(|v| (v as u16).clamp(1, 60))
                .unwrap_or(def.minutes_before),
            manual_change_enabled: registry::read_hkcu_flag(
                registry::H_SUPER_KEY,
                KEY_MANUAL_NOTIFY,
            )
            .unwrap_or(def.manual_change_enabled),
        }
    }

    pub fn save_notify_config(cfg: &NotifyConfig) -> Result<(), String> {
        let mins = u32::from(cfg.clamped_minutes());
        registry::write_hkcu_flag(registry::H_SUPER_KEY, KEY_PRE_NOTIFY, Some(cfg.pre_switch_enabled))?;
        registry::write_hkcu_dword(registry::H_SUPER_KEY, KEY_NOTIFY_MINUTES, Some(mins))?;
        registry::write_hkcu_flag(
            registry::H_SUPER_KEY,
            KEY_MANUAL_NOTIFY,
            Some(cfg.manual_change_enabled),
        )?;
        win32::signal_show_event("Local\\MagicDeckRefresh");
        Ok(())
    }

    pub fn enqueue_action(action: ToastAction, target: Option<ActionTarget>) -> Result<(), String> {
        let ts = chrono::Utc::now().timestamp_millis();
        if target.is_some_and(|t| t.at_ms <= ts) {
            return Err("This scheduled switch has already passed.".into());
        }
        let query = target.map(ActionTarget::query).unwrap_or_default();
        let payload = format!("{ts}:{}{query}", action.encode());
        registry::write_hkcu_string(registry::H_SUPER_KEY, KEY_PENDING_ACTION, Some(&payload))?;
        win32::signal_show_event("Local\\MagicDeckRefresh");
        Ok(())
    }

    pub fn take_pending_action(now: i64, current_start: i64, expected: ActionTarget) -> Option<ToastAction> {
        let raw = registry::read_hkcu_string(registry::H_SUPER_KEY, KEY_PENDING_ACTION)?;
        registry::write_hkcu_string(registry::H_SUPER_KEY, KEY_PENDING_ACTION, None).ok()?;
        pending_action(&raw, now, current_start, expected)
    }

    pub fn clear_pending_action() {
        let _ = registry::write_hkcu_string(registry::H_SUPER_KEY, KEY_PENDING_ACTION, None);
    }

    /// Registers `MagicDeck.AutoTheme` AUMID and `magicdeck-theme://` protocol pointing
    /// back to the installed MagicDeck.exe so toast buttons reuse the single tray host.
    pub fn ensure_registration() {
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let exe_str = exe.to_string_lossy();
        let aumid = format!(r"Software\Classes\AppUserModelId\{APP_ID}");
        let _ = registry::write_hkcu_string(&aumid, "DisplayName", Some("MagicDeck"));
        let _ = registry::write_hkcu_string(&aumid, "IconBackgroundColor", Some("FF202020"));

        let proto = format!(r"Software\Classes\{PROTOCOL_SCHEME}");
        let _ = registry::write_hkcu_string(&proto, "", Some("URL:MagicDeck AutoTheme Protocol"));
        let _ = registry::write_hkcu_string(&proto, "URL Protocol", Some(""));

        let cmd_key = format!(r"Software\Classes\{PROTOCOL_SCHEME}\shell\open\command");
        let cmd = format!("\"{exe_str}\" --auto-theme-action \"%1\"");
        let _ = registry::write_hkcu_string(&cmd_key, "", Some(&cmd));
    }

    fn format_local_hhmm(utc_ms: i64) -> String {
        chrono::DateTime::<chrono::Utc>::from_timestamp_millis(utc_ms)
            .map(|dt| dt.with_timezone(&chrono::Local).format("%H:%M").to_string())
            .unwrap_or_else(|| "--:--".into())
    }

    pub fn show_pre_switch_toast(
        next_theme: ThemeTarget,
        minutes_remaining: u16,
        target: ActionTarget,
        with_cursors: bool,
    ) {
        ensure_registration();
        let lang = crate::i18n::resolved_lang();
        let hhmm = format_local_hhmm(target.at_ms);
        let query = escape_xml(&target.query());
        let (title, body, btn_now, btn_postpone, btn_skip) =
            format_pre_switch_text(lang, next_theme, &hhmm, minutes_remaining, with_cursors);
        let xml = format!(
            "<toast scenario=\"reminder\">\
              <visual><binding template=\"ToastGeneric\">\
                <text>{}</text>\
                <text>{}</text>\
              </binding></visual>\
              <actions>\
                <action content=\"{}\" activationType=\"protocol\" arguments=\"{PROTOCOL_SCHEME}://switch-now{query}\" />\
                <action content=\"{}\" activationType=\"protocol\" arguments=\"{PROTOCOL_SCHEME}://postpone{query}\" />\
                <action content=\"{}\" activationType=\"protocol\" arguments=\"{PROTOCOL_SCHEME}://skip{query}\" />\
              </actions>\
            </toast>",
            escape_xml(&title),
            escape_xml(&body),
            escape_xml(btn_now),
            escape_xml(btn_postpone),
            escape_xml(btn_skip),
        );
        spawn_toast_xml(xml, TOAST_PRE_TAG, target.at_ms);
    }

    pub fn show_manual_change_toast(applied_theme: ThemeTarget, target: ActionTarget) {
        ensure_registration();
        let lang = crate::i18n::resolved_lang();
        let next_hhmm = format_local_hhmm(target.at_ms);
        let query = escape_xml(&target.query());
        let (title, body, btn_resume) = format_manual_change_text(lang, applied_theme, &next_hhmm);
        let xml = format!(
            "<toast>\
              <visual><binding template=\"ToastGeneric\">\
                <text>{}</text>\
                <text>{}</text>\
              </binding></visual>\
              <actions>\
                <action content=\"{}\" activationType=\"protocol\" arguments=\"{PROTOCOL_SCHEME}://restore-auto{query}\" />\
              </actions>\
            </toast>",
            escape_xml(&title),
            escape_xml(&body),
            escape_xml(btn_resume),
        );
        let expiry = target.at_ms.min(chrono::Utc::now().timestamp_millis() + 180_000);
        spawn_toast_xml(xml, TOAST_MANUAL_TAG, expiry);
    }

    pub fn dismiss_manual_change_toast() {
        spawn_dismiss_toast(TOAST_MANUAL_TAG);
    }

    pub fn dismiss_pre_switch_toast() {
        spawn_dismiss_toast(TOAST_PRE_TAG);
    }

    pub fn dismiss_all_toasts() {
        TOAST_POSSIBLY_ACTIVE.store(false, Ordering::Relaxed);
        let _ = registry::write_hkcu_flag(registry::H_SUPER_KEY, KEY_TOAST_ACTIVE, None);
        let script = format!(
            "$null = [Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime]; \
             [Windows.UI.Notifications.ToastNotificationManager]::History.Remove('{TOAST_PRE_TAG}', '{TOAST_GROUP}', '{APP_ID}'); \
             [Windows.UI.Notifications.ToastNotificationManager]::History.Remove('{TOAST_MANUAL_TAG}', '{TOAST_GROUP}', '{APP_ID}');"
        );
        enqueue_toast_script(script);
    }

    /// Single FIFO worker keeps rapid show -> dismiss -> show calls strictly ordered.
    fn enqueue_toast_script(script: String) {
        use std::sync::{mpsc, OnceLock};
        static TX: OnceLock<mpsc::Sender<String>> = OnceLock::new();
        let tx = TX.get_or_init(|| {
            let (tx, rx) = mpsc::channel::<String>();
            let _ = std::thread::Builder::new()
                .name("md-theme-toast".into())
                .spawn(move || {
                    while let Ok(cmd) = rx.recv() {
                        run_hidden_powershell(&cmd);
                    }
                });
            tx
        });
        let _ = tx.send(script);
    }

    fn run_hidden_powershell(script: &str) {
        let mut utf16_bytes = Vec::with_capacity(script.len() * 2);
        for u in script.encode_utf16() {
            utf16_bytes.extend_from_slice(&u.to_le_bytes());
        }
        let encoded = base64_encode(&utf16_bytes);
        let _ = Command::new(win32::system32_powershell())
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-EncodedCommand",
                &encoded,
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }

    fn spawn_toast_xml(xml: String, tag: &'static str, expiry_ms: i64) {
        TOAST_POSSIBLY_ACTIVE.store(true, Ordering::Relaxed);
        let _ = registry::write_hkcu_flag(registry::H_SUPER_KEY, KEY_TOAST_ACTIVE, Some(true));
        let encoded_xml = base64_encode(xml.as_bytes());
        let script = format!(
            "$xmlText = [System.Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{encoded_xml}')); \
             $null = [Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime]; \
             $null = [Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom, ContentType = WindowsRuntime]; \
             $doc = New-Object Windows.Data.Xml.Dom.XmlDocument; $doc.LoadXml($xmlText); \
             $toast = New-Object Windows.UI.Notifications.ToastNotification $doc; \
             $toast.Tag = '{tag}'; $toast.Group = '{TOAST_GROUP}'; \
             $toast.ExpirationTime = [DateTimeOffset]::FromUnixTimeMilliseconds({expiry_ms}); \
             [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('{APP_ID}').Show($toast);"
        );
        enqueue_toast_script(script);
    }

    fn spawn_dismiss_toast(tag: &'static str) {
        let script = format!(
            "$null = [Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime]; \
             [Windows.UI.Notifications.ToastNotificationManager]::History.Remove('{tag}', '{TOAST_GROUP}', '{APP_ID}');"
        );
        enqueue_toast_script(script);
    }
}

#[cfg(windows)]
pub use native::{
    clear_pending_action, dismiss_all_toasts, dismiss_pre_switch_toast, dismiss_manual_change_toast, enqueue_action,
    ensure_registration, has_potentially_active_toasts, read_notify_config, save_notify_config,
    show_manual_change_toast, show_pre_switch_toast, take_pending_action,
};

#[cfg(not(windows))]
pub fn has_potentially_active_toasts() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_protocol_and_bare_toast_actions() {
        assert_eq!(parse_action("magicdeck-theme://switch-now"), Some(ToastAction::SwitchNow));
        assert_eq!(parse_action("MAGICDECK-THEME://postpone?min=60"), Some(ToastAction::PostponeMinutes(60)));
        assert_eq!(parse_action("magicdeck-theme://skip/"), Some(ToastAction::SkipCurrent));
        assert_eq!(parse_action("restore-auto"), Some(ToastAction::RestoreAuto));
        assert_eq!(parse_action("postpone:999"), Some(ToastAction::PostponeMinutes(240)));
        assert_eq!(parse_action("invalid"), None);
    }

    #[test]
    fn notification_targets_survive_location_wait_but_cannot_move_to_another_switch() {
        let target = ActionTarget { revision: 7, at_ms: 1_000_000 };
        let link = format!("magicdeck-theme://postpone{}", target.query());
        assert_eq!(parse_request(&link), Some((ToastAction::PostponeMinutes(60), Some(target))));
        assert_eq!(escape_xml(&target.query()), "?at=1000000&amp;rev=7");
        let saved = format!("980000:postpone:60{}", target.query());
        assert_eq!(pending_action(&saved, 992_000, 100, target), Some(ToastAction::PostponeMinutes(60)));
        assert_eq!(pending_action(&saved, 1_000_001, 1_000_000, ActionTarget { at_ms: 2_000_000, ..target }), None);
        assert_eq!(pending_action(&saved, 990_000, 100, ActionTarget { revision: 8, ..target }), None);
        assert_eq!(pending_action(&saved, 990_000, 100, ActionTarget { at_ms: 2_000_000, ..target }), None);
        assert_eq!(pending_action("980000:skip", 990_000, 100, target), Some(ToastAction::SkipCurrent));
        assert_eq!(pending_action("980000:skip", 990_000, 985_000, target), None);
        assert_eq!(pending_action("1:restore-auto", 990_000, 0, target), None);
        assert_eq!(parse_request("magicdeck-theme://skip?at=abc&rev=7"), None);
    }

    #[test]
    fn pre_switch_timing_and_dedupe_behave_cleanly() {
        let boundary = 10_000_000i64;
        // Too early (10m before with 5m lead)
        assert_eq!(should_fire_pre_switch(true, 5, boundary - 600_000, boundary, None, None, None), None);
        // Inside lead window (5m before)
        assert_eq!(should_fire_pre_switch(true, 5, boundary - 300_000, boundary, None, None, None), Some(5));
        // Deduplicated once already notified
        assert_eq!(should_fire_pre_switch(true, 5, boundary - 120_000, boundary, Some(boundary), None, None), None);
        // Skipped boundary suppresses notification
        assert_eq!(should_fire_pre_switch(true, 5, boundary - 120_000, boundary, None, Some(boundary), None), None);
        // Postponed suppresses notification until expiry
        assert_eq!(should_fire_pre_switch(true, 5, boundary - 120_000, boundary, None, None, Some(boundary + 30_000)), None);
        // Disabled suppresses notification
        assert_eq!(should_fire_pre_switch(false, 5, boundary - 120_000, boundary, None, None, None), None);
    }

    #[test]
    fn toast_text_reflects_cursor_toggle_and_buttons() {
        let (_, body_no_cur, b1, b2, b3) = format_pre_switch_text("zh", ThemeTarget::Dark, "19:00", 5, false);
        assert!(body_no_cur.contains("19:00") && body_no_cur.contains("5") && !body_no_cur.contains("鼠标指针"));
        assert_eq!((b1, b2, b3), ("立即切换", "推迟 1 小时", "跳过本次"));
        let (_, body_cur, _, _, _) = format_pre_switch_text("zh", ThemeTarget::Light, "07:00", 5, true);
        assert!(body_cur.contains("鼠标指针"));
    }
}
