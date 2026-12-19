use crate::features::keyboard_light;
use crate::native::registry::{self, H_SUPER_KEY};
use crate::native::win32;
use chrono::{Duration, Local, NaiveDateTime, Timelike};

const PAUSED_WINDOW_KEY: &str = "Light.SchedulePausedWindow";

pub fn should_be_on(hour: u32, start_hour: u32, end_hour: u32) -> bool {
    if start_hour == end_hour {
        return false;
    }
    if start_hour < end_hour {
        hour >= start_hour && hour < end_hour
    } else {
        hour >= start_hour || hour < end_hour
    }
}

pub fn desired_level<'a>(hour: u32, start_hour: u32, end_hour: u32, level: &'a str) -> &'a str {
    if should_be_on(hour, start_hour, end_hour) {
        level
    } else {
        "Off"
    }
}

/// Identifies the active schedule span (`ON:YYYY-MM-DD:HH` or `OFF:YYYY-MM-DD:HH`) so a manual
/// override only suppresses `tick()` until the next schedule boundary hour.
pub fn current_window_tag(now: NaiveDateTime, start_hour: u32, end_hour: u32) -> String {
    let sh = start_hour % 24;
    let eh = end_hour % 24;
    if sh == eh {
        return "DISABLED".to_string();
    }
    let h = now.hour();
    let on = should_be_on(h, sh, eh);
    let boundary_hour = if on { sh } else { eh };
    let date = if h >= boundary_hour {
        now.date()
    } else {
        now.date() - Duration::days(1)
    };
    let kind = if on { "ON" } else { "OFF" };
    format!("{kind}:{}:{boundary_hour:02}", date.format("%Y-%m-%d"))
}

pub fn is_enabled() -> bool {
    registry::read_hkcu_flag(H_SUPER_KEY, "Light.ScheduleEnabled").unwrap_or(false)
}

pub fn clear_pause() {
    let _ = registry::write_hkcu_string(H_SUPER_KEY, PAUSED_WINDOW_KEY, None);
}

pub fn pause_for_current_window() {
    if !is_enabled() {
        return;
    }
    let tag = current_window_tag(Local::now().naive_local(), start_hour(), end_hour());
    let _ = registry::write_hkcu_string(H_SUPER_KEY, PAUSED_WINDOW_KEY, Some(&tag));
}

pub fn is_paused() -> bool {
    if !is_enabled() {
        return false;
    }
    let cur = current_window_tag(Local::now().naive_local(), start_hour(), end_hour());
    registry::read_hkcu_string(H_SUPER_KEY, PAUSED_WINDOW_KEY).as_deref() == Some(cur.as_str())
}

pub fn set_enabled(on: bool) {
    let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Light.ScheduleEnabled", Some(on));
    clear_pause();
    if on {
        let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Light.ThemeEnabled", Some(false));
        let _ = registry::write_hkcu_string(H_SUPER_KEY, "Light.ThemeOverride", None);
    }
}

pub fn set_start_hour(hour: u32) {
    let _ = registry::write_hkcu_dword(H_SUPER_KEY, "Light.ScheduleStartHour", Some(hour % 24));
    clear_pause();
}

pub fn set_end_hour(hour: u32) {
    let _ = registry::write_hkcu_dword(H_SUPER_KEY, "Light.ScheduleEndHour", Some(hour % 24));
    clear_pause();
}

pub fn set_level(level: &str) {
    if matches!(level, "Dim" | "Bright") {
        let _ = registry::write_hkcu_string(H_SUPER_KEY, "Light.ScheduleLevel", Some(level));
        clear_pause();
    }
}

pub fn start_hour() -> u32 {
    registry::read_hkcu_dword(H_SUPER_KEY, "Light.ScheduleStartHour").unwrap_or(19) % 24
}

pub fn end_hour() -> u32 {
    registry::read_hkcu_dword(H_SUPER_KEY, "Light.ScheduleEndHour").unwrap_or(7) % 24
}

pub fn level() -> String {
    registry::read_hkcu_string(H_SUPER_KEY, "Light.ScheduleLevel")
        .filter(|s| matches!(s.as_str(), "Dim" | "Bright" | "Auto"))
        .unwrap_or_else(|| "Dim".into())
}

/// Computes milliseconds until the next local hour boundary (+1 s margin so `hour()` has rolled over).
pub fn ms_until_next_hour(now: NaiveDateTime) -> u32 {
    let cur_secs = now.minute() * 60 + now.second();
    let cur_ms = cur_secs * 1000 + (now.nanosecond() / 1_000_000);
    let remaining = 3_600_000u64.saturating_sub(u64::from(cur_ms)).saturating_add(1_000);
    remaining.clamp(1_000, 3_601_000) as u32
}

pub fn tick() -> bool {
    if !is_enabled() || !keyboard_light::is_supported() || !win32::is_elevated() {
        return false;
    }
    if keyboard_light::is_automation_suspended() {
        return false;
    }
    let now = Local::now().naive_local();
    let tag = current_window_tag(now, start_hour(), end_hour());
    if let Some(paused_tag) = registry::read_hkcu_string(H_SUPER_KEY, PAUSED_WINDOW_KEY) {
        if paused_tag == tag {
            return false;
        }
        clear_pause();
    }
    let target = desired_level(now.hour(), start_hour(), end_hour(), &level()).to_string();
    let current = keyboard_light::read_effective_mode()
        .or_else(|| registry::read_hkcu_string(H_SUPER_KEY, "Light.Current"))
        .unwrap_or_else(|| "Off".into());
    if current == target {
        return false;
    }
    keyboard_light::apply_mode_automated(&target).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    #[test]
    fn daytime_window_works() {
        assert!(!should_be_on(8, 9, 17));
        assert!(should_be_on(9, 9, 17));
        assert!(should_be_on(16, 9, 17));
        assert!(!should_be_on(17, 9, 17));
    }

    #[test]
    fn overnight_window_wraps_midnight() {
        assert!(!should_be_on(18, 19, 7));
        assert!(should_be_on(19, 19, 7));
        assert!(should_be_on(23, 19, 7));
        assert!(should_be_on(0, 19, 7));
        assert!(should_be_on(6, 19, 7));
        assert!(!should_be_on(7, 19, 7));
    }

    #[test]
    fn equal_hours_never_turns_on() {
        for h in 0..24 {
            assert!(!should_be_on(h, 12, 12));
        }
        assert_eq!(desired_level(22, 19, 7, "Bright"), "Bright");
        assert_eq!(desired_level(12, 19, 7, "Bright"), "Off");
    }

    #[test]
    fn overnight_window_tags_preserve_span_across_midnight_and_flip_at_end() {
        let d1 = NaiveDate::from_ymd_opt(2026, 12, 15).unwrap();
        let d2 = NaiveDate::from_ymd_opt(2026, 12, 16).unwrap();
        let evening = d1.and_hms_opt(20, 54, 0).unwrap();
        let after_midnight = d2.and_hms_opt(2, 10, 0).unwrap();
        let morning_off = d2.and_hms_opt(7, 5, 0).unwrap();

        assert_eq!(current_window_tag(evening, 19, 7), "ON:2026-12-15:19");
        assert_eq!(current_window_tag(after_midnight, 19, 7), "ON:2026-12-15:19");
        assert_eq!(current_window_tag(morning_off, 19, 7), "OFF:2026-12-16:07");
    }

    #[test]
    fn ms_until_next_hour_targets_next_boundary_with_margin() {
        let d = NaiveDate::from_ymd_opt(2026, 12, 20).unwrap();
        assert_eq!(ms_until_next_hour(d.and_hms_opt(20, 59, 50).unwrap()), 11_000);
        assert_eq!(ms_until_next_hour(d.and_hms_opt(20, 0, 0).unwrap()), 3_601_000);
        assert_eq!(
            ms_until_next_hour(d.and_hms_milli_opt(23, 59, 59, 500).unwrap()),
            1_500
        );
    }
}
