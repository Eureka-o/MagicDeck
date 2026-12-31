//! Pure refresh policy, independently testable on non-Windows hosts.
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefreshKind {
    Bootstrap,
    Full,
    Telemetry,
}

pub(crate) fn choose_refresh(periodic: bool, since_full: Duration) -> RefreshKind {
    if !periodic || since_full >= Duration::from_secs(120) {
        RefreshKind::Full
    } else {
        RefreshKind::Telemetry
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_minute_of_periodic_ticks_never_triggers_full_settings_reads() {
        for seconds in (3..=60).step_by(3) {
            assert_eq!(choose_refresh(true, Duration::from_secs(seconds)), RefreshKind::Telemetry);
        }
    }

    #[test]
    fn explicit_events_are_always_full_and_missed_events_reconcile_later() {
        assert_eq!(choose_refresh(false, Duration::ZERO), RefreshKind::Full);
        assert_eq!(choose_refresh(true, Duration::from_secs(119)), RefreshKind::Telemetry);
        assert_eq!(choose_refresh(true, Duration::from_secs(120)), RefreshKind::Full);
    }
}
