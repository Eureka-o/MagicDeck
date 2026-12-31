//! Shared cold/hot routing across the preview and legacy host.
//! Named-string protocol stays compatible with the tray.
use crate::native::{registry, win32};
use std::sync::atomic::{AtomicBool, Ordering};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0},
    System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject},
};
use std::ptr::null;

const PENDING_KEY: &str = "App.PendingPage";
pub const UI_SHOW_EVENT: &str = "Local\\MagicDeckUiShow";
pub const UI_REFRESH_EVENT: &str = "Local\\MagicDeckUiRefresh";
pub const UI_QUIT_EVENT: &str = "Local\\MagicDeckUiQuit";
pub const GLOBAL_QUIT_EVENT: &str = "Local\\MagicDeckQuit";

// Keep each producer/consumer's read-clear sequence atomic within the shared
// protocol. All current executable paths use this mutex. An older executable
// may still use the old key unsynchronized; migration A/B must not overlap.
struct PendingLock(HANDLE);
impl PendingLock {
    fn acquire() -> Option<Self> {
        let name: Vec<u16> = "Local\\MagicDeckPendingPage".encode_utf16().chain(Some(0)).collect();
        let handle = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
        if handle.is_null() { return None; }
        let wait = unsafe { WaitForSingleObject(handle, 200) };
        if !matches!(wait, WAIT_OBJECT_0 | WAIT_ABANDONED) {
            unsafe { CloseHandle(handle); }
            return None;
        }
        Some(Self(handle))
    }
}
impl Drop for PendingLock {
    fn drop(&mut self) {
        unsafe { ReleaseMutex(self.0); CloseHandle(self.0); }
    }
}
pub fn write_pending_page(page: Option<&str>) -> Result<(), String> {
    let _lock = PendingLock::acquire().ok_or_else(|| "UI pending-page lock unavailable".to_string())?;
    registry::write_hkcu_string(registry::H_SUPER_KEY, PENDING_KEY, page)
}

pub fn take_pending_page() -> Option<String> {
    let Some(_lock) = PendingLock::acquire() else {
        crate::maintenance::logger::warn("UI pending-page lock unavailable");
        return None;
    };
    let page = registry::read_hkcu_string(registry::H_SUPER_KEY, PENDING_KEY);
    if page.is_some() && registry::write_hkcu_string(registry::H_SUPER_KEY, PENDING_KEY, None).is_err() {
        // Fail closed rather than applying an uncleared route repeatedly.
        crate::maintenance::logger::warn("UI pending-page clear failed");
        return None;
    }
    page
}
fn prefer_explicit<T>(explicit: Option<T>, pending: Option<T>) -> Option<T> { explicit.or(pending) }
pub fn consume_initial_page(explicit: Option<String>) -> Option<String> {
    // Always clear any stale pending value, even if the command line supplied
    // the initial route. None from a hot Show event means focus-only.
    prefer_explicit(explicit, take_pending_page())
}

/// Startup-only bounded retry. Called on an external launcher, not the
/// active UI message loop nor a permanent polling timer.
pub fn signal_ui_show_with_retry() -> bool {
    for attempt in 0..=10 {
        if win32::signal_show_event(UI_SHOW_EVENT) { return true; }
        if attempt < 10 { std::thread::sleep(std::time::Duration::from_millis(50)); }
    }
    false
}

/// The tray message loop must remain responsive during a cold launch race.
/// Coalesce simultaneous transient retries in one worker.
pub fn signal_ui_show_from_tray() {
    static RETRY: AtomicBool = AtomicBool::new(false);
    if win32::signal_show_event(UI_SHOW_EVENT) { return; }
    if RETRY.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err() { return; }
    if std::thread::Builder::new().name("md-ui-show-retry".into()).spawn(|| {
        if !signal_ui_show_with_retry() { crate::maintenance::logger::warn("UI show event unavailable"); }
        RETRY.store(false, Ordering::Release);
    }).is_err() { RETRY.store(false, Ordering::Release); }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn initial_explicit_route_wins_over_stale_pending() {
        assert_eq!(prefer_explicit(Some("security"), Some("home")), Some("security"));
        assert_eq!(prefer_explicit(None, Some("popup")), Some("popup"));
        assert_eq!(prefer_explicit::<&str>(None, None), None);
    }
    #[test] fn explicit_empty_route_is_not_focus_only() {
        assert_eq!(prefer_explicit(Some(""), Some("home")), Some(""));
    }
}
