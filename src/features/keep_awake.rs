use crate::native::registry::{self, H_SUPER_KEY};
use crate::native::named_mutex::Guard as NamedMutexGuard;
use crate::native::win32;
use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use std::sync::{Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration as WaitDuration, Instant};

const UNTIL_TURNED_OFF: &str = "until turned off";
const VK_F15: u16 = 0x7E;
const REFRESH_EVENT: &str = "Local\\MagicDeckRefresh";
const SINGLE_INSTANCE_MUTEX: &str = "Local\\MagicDeckSingleInstance";
const INTENT_MUTEX: &str = "Local\\MagicDeckAwakeIntent";
const OWNER_MUTEX: &str = "Local\\MagicDeckAwakeOwner";
const INTENT_WAIT_MS: u32 = 200;
const HANDOFF_POLL: WaitDuration = WaitDuration::from_millis(500);
const APPS_HEARTBEAT: WaitDuration = WaitDuration::from_secs(15);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeepAwakeState {
    pub active: bool,
    pub until_iso: Option<String>,
    pub chosen_minutes: Option<u32>,
    pub keep_screen_on: bool,
    pub keep_apps_active: bool,
    pub remote_mode: bool,
}

struct OwnerCtrl {
    game_override: bool,
    shutdown: bool,
    dirty: bool,
    handle: Option<JoinHandle<()>>,
}

struct Owner {
    ctrl: Mutex<OwnerCtrl>,
    wake: Condvar,
    shutdown_lock: Mutex<()>,
}

impl Owner {
    const fn new() -> Self {
        Self {
            ctrl: Mutex::new(OwnerCtrl {
                game_override: false,
                shutdown: false,
                dirty: false,
                handle: None,
            }),
            wake: Condvar::new(),
            shutdown_lock: Mutex::new(()),
        }
    }

    fn sync(&self, game_override: Option<bool>, run: impl FnOnce() + Send + 'static) {
        let mut ctrl = self.ctrl.lock().unwrap_or_else(|e| e.into_inner());
        if ctrl.shutdown {
            return;
        }
        if let Some(active) = game_override {
            ctrl.game_override = active;
        }
        if ctrl.handle.as_ref().is_some_and(JoinHandle::is_finished) {
            if let Some(handle) = ctrl.handle.take() {
                let _ = handle.join();
            }
        }
        if ctrl.handle.is_none() && game_override != Some(false) {
            match thread::Builder::new().name("md-keep-awake".into()).spawn(run) {
                Ok(handle) => ctrl.handle = Some(handle),
                Err(err) => crate::maintenance::logger::warn(&format!("Keep-awake owner: {err}")),
            }
        }
        ctrl.dirty = true;
        self.wake.notify_all();
    }

    fn wait(&self, duration: Option<WaitDuration>) {
        let ctrl = self.ctrl.lock().unwrap_or_else(|e| e.into_inner());
        if ctrl.dirty || ctrl.shutdown {
            return;
        }
        match duration {
            Some(duration) => {
                let _wait = self.wake.wait_timeout(ctrl, duration).unwrap_or_else(|e| e.into_inner());
            }
            None => {
                let _wait = self.wake.wait(ctrl).unwrap_or_else(|e| e.into_inner());
            }
        }
    }

    fn shutdown(&self) {
        let _joining = self.shutdown_lock.lock().unwrap_or_else(|e| e.into_inner());
        let handle = {
            let mut ctrl = self.ctrl.lock().unwrap_or_else(|e| e.into_inner());
            // A late refresh must not reopen this host after shutdown.
            ctrl.shutdown = true;
            ctrl.game_override = false;
            self.wake.notify_all();
            ctrl.handle.take()
        };
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }

    fn resume(&self, run: impl FnOnce() + Send + 'static) {
        let _joining = self.shutdown_lock.lock().unwrap_or_else(|e| e.into_inner());
        // Only explicit host initialization can reopen a stopped owner.
        // WinUI startup can fall back to the classic tray in this process.
        self.ctrl.lock().unwrap_or_else(|e| e.into_inner()).shutdown = false;
        self.sync(None, run);
    }
}

static OWNER: Owner = Owner::new();

// Separate locks let a window update the intent while the tray owns execution state.
fn lock_intent() -> Result<NamedMutexGuard, String> {
    NamedMutexGuard::acquire(INTENT_MUTEX, INTENT_WAIT_MS)
}

struct CanonicalIntent {
    user_active: bool,
    until: Option<DateTime<Utc>>,
    until_forever: bool,
    expired: bool,
    chosen_minutes: Option<u32>,
    keep_screen_on: bool,
    keep_apps_active: bool,
    remote_mode: bool,
}

fn read_canonical_intent(now: DateTime<Utc>) -> CanonicalIntent {
    let keep_screen_on = registry::read_hkcu_flag(H_SUPER_KEY, "Awake.Screen").unwrap_or(false);
    let keep_apps_active = registry::read_hkcu_flag(H_SUPER_KEY, "Awake.Apps").unwrap_or(false);
    let remote_mode = registry::read_hkcu_flag(H_SUPER_KEY, "Awake.Remote").unwrap_or(false);
    let stored = registry::read_hkcu_string(H_SUPER_KEY, "Awake.Until");

    let mut until = None;
    let mut until_forever = false;
    let mut expired = false;
    let mut chosen_minutes = None;

    if let Some(text) = stored.as_deref() {
        match parse_stored_until(text, now) {
            StoredUntil::Forever => {
                until_forever = true;
            }
            StoredUntil::Active(utc) => {
                until = Some(utc);
                chosen_minutes =
                    registry::read_hkcu_dword(H_SUPER_KEY, "Awake.Minutes").filter(|&m| m > 0);
            }
            StoredUntil::Expired => {
                expired = true;
            }
        }
    } else if remote_mode {
        until_forever = true;
    }

    CanonicalIntent {
        user_active: until_forever || until.is_some(),
        until,
        until_forever,
        expired,
        chosen_minutes,
        keep_screen_on,
        keep_apps_active,
        remote_mode,
    }
}

fn compute_execution_flags(
    user_active: bool,
    remote_mode: bool,
    keep_screen_on: bool,
    game_override: bool,
) -> (bool, bool) {
    let need_system = user_active || game_override;
    let need_screen = (user_active && !remote_mode && keep_screen_on) || game_override;
    (need_system, need_screen)
}

pub fn snapshot() -> KeepAwakeState {
    let _intent_lock = lock_intent().ok();
    let intent = read_canonical_intent(Utc::now());
    let until_iso = if intent.until_forever {
        Some(UNTIL_TURNED_OFF.to_string())
    } else {
        intent.until.map(|t| t.to_rfc3339())
    };
    KeepAwakeState {
        active: intent.user_active,
        until_iso,
        chosen_minutes: intent.chosen_minutes,
        keep_screen_on: intent.keep_screen_on,
        keep_apps_active: intent.keep_apps_active,
        remote_mode: if intent.expired {
            false
        } else {
            intent.remote_mode
        },
    }
}

#[derive(Debug, PartialEq, Eq)]
enum StoredUntil {
    Forever,
    Active(DateTime<Utc>),
    Expired,
}

fn parse_stored_until(text: &str, now: DateTime<Utc>) -> StoredUntil {
    if text == UNTIL_TURNED_OFF {
        return StoredUntil::Forever;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(text) {
        let utc = dt.with_timezone(&Utc);
        if utc > now {
            return StoredUntil::Active(utc);
        }
    }
    StoredUntil::Expired
}

fn clear_intent() -> Result<(), String> {
    // Clear Remote before Until so an interrupted stop cannot revive the
    // legacy remote-only intent.
    registry::write_hkcu_flag(H_SUPER_KEY, "Awake.Remote", None)?;
    registry::write_hkcu_string(H_SUPER_KEY, "Awake.Until", None)?;
    registry::write_hkcu_dword(H_SUPER_KEY, "Awake.Minutes", None)
}

struct ExecutionOwner {
    _lease: NamedMutexGuard,
    flags: Option<(bool, bool)>,
}

impl ExecutionOwner {
    fn sync(&mut self, flags: (bool, bool)) {
        if self.flags != Some(flags) {
            if self.flags.unwrap_or_default() != flags {
                win32::set_execution_state(flags.0, flags.1);
            }
            let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Awake.LiveActive", Some(flags.0));
            self.flags = Some(flags);
        }
    }
}

impl Drop for ExecutionOwner {
    fn drop(&mut self) {
        // Release this thread's execution state and status before the next
        // process can acquire the lease.
        self.sync((false, false));
    }
}

fn owner_loop() {
    let window_only = crate::reactor::is_window_only_mode();
    let mut execution = None;
    let mut next_apps_tick = None;

    loop {
        let game_override = {
            let mut ctrl = OWNER.ctrl.lock().unwrap_or_else(|e| e.into_inner());
            if ctrl.shutdown {
                return;
            }
            ctrl.dirty = false;
            ctrl.game_override
        };

        if window_only && win32::is_single_instance_running(SINGLE_INSTANCE_MUTEX) {
            execution = None;
            next_apps_tick = None;
            OWNER.wait(None);
            continue;
        }
        if execution.is_none() {
            match NamedMutexGuard::try_acquire(OWNER_MUTEX, 0) {
                Ok(Some(lease)) => execution = Some(ExecutionOwner { _lease: lease, flags: None }),
                Ok(None) => {
                    OWNER.wait(Some(HANDOFF_POLL));
                    continue;
                }
                Err(err) => {
                    crate::maintenance::logger::warn(&format!("Keep-awake lease: {err}"));
                    OWNER.wait(Some(APPS_HEARTBEAT));
                    continue;
                }
            }
        }

        let Ok(intent_lock) = lock_intent() else {
            OWNER.wait(Some(HANDOFF_POLL));
            continue;
        };
        // Read the current intent while holding the same lock as start/stop.
        // A wake for an elapsed deadline can never clear a replacement intent.
        let intent = read_canonical_intent(Utc::now());
        let cleared_expired = intent.expired
            && read_canonical_intent(Utc::now()).expired
            && clear_intent().is_ok();
        let flags = compute_execution_flags(
            intent.user_active,
            intent.remote_mode,
            intent.keep_screen_on,
            game_override,
        );
        if let Some(execution) = &mut execution {
            execution.sync(flags);
        }

        let now = Instant::now();
        if intent.user_active && intent.keep_apps_active {
            let tick = next_apps_tick.get_or_insert(now + APPS_HEARTBEAT);
            if now >= *tick {
                win32::tap_key(VK_F15);
                *tick = now + APPS_HEARTBEAT;
            }
        } else {
            next_apps_tick = None;
        }
        drop(intent_lock);
        if cleared_expired {
            crate::reactor::notify_refresh();
        }

        let handoff = if window_only && flags.0 {
            Some(HANDOFF_POLL)
        } else {
            if window_only {
                execution = None;
            }
            None
        };
        let deadline = intent.until.map(|t| (t - Utc::now()).to_std().unwrap_or_default());
        let apps_wait = next_apps_tick.map(|t| t.saturating_duration_since(Instant::now()));
        OWNER.wait(deadline.into_iter().chain(apps_wait).chain(handoff).min());
    }
}

pub fn set_game_override(active: bool) {
    OWNER.sync(Some(active), owner_loop);
}

pub fn sync_host() {
    OWNER.sync(None, owner_loop);
}

pub fn shutdown_host() {
    OWNER.shutdown();
}

fn notify_or_sync() {
    if !crate::reactor::is_window_only_mode() {
        sync_host();
    } else {
        let _ = win32::signal_show_event(REFRESH_EVENT);
        if !win32::is_single_instance_running(SINGLE_INSTANCE_MUTEX) {
            sync_host();
        }
    }
}

pub fn resume_if_needed() {
    OWNER.resume(owner_loop);
}

fn write_start_intent(minutes: Option<u32>, remote_mode: bool) -> Result<(), String> {
    let _lock = lock_intent()?;
    let (until, minutes) = match minutes {
        Some(m) if m > 0 => {
            let end = Utc::now() + Duration::minutes(m as i64);
            (end.to_rfc3339(), m)
        }
        _ => (UNTIL_TURNED_OFF.to_owned(), 0),
    };
    registry::write_hkcu_dword(H_SUPER_KEY, "Awake.Minutes", Some(minutes))?;
    registry::write_hkcu_string(H_SUPER_KEY, "Awake.Until", Some(&until))?;
    registry::write_hkcu_flag(H_SUPER_KEY, "Awake.Remote", remote_mode.then_some(true))
}

pub fn start(minutes: Option<u32>) -> Result<(), String> {
    write_start_intent(minutes, false)?;
    notify_or_sync();
    Ok(())
}

pub fn stop() {
    if let Err(err) = lock_intent().and_then(|_lock| clear_intent()) {
        crate::maintenance::logger::warn(&format!("Could not stop keep-awake: {err}"));
    }
    notify_or_sync();
}

pub fn set_keep_screen_on(on: bool) -> Result<(), String> {
    {
        let _lock = lock_intent()?;
        registry::write_hkcu_flag(H_SUPER_KEY, "Awake.Screen", Some(on))?;
    }
    notify_or_sync();
    Ok(())
}

pub fn set_keep_apps_active(on: bool) -> Result<(), String> {
    {
        let _lock = lock_intent()?;
        registry::write_hkcu_flag(H_SUPER_KEY, "Awake.Apps", Some(on))?;
    }
    notify_or_sync();
    Ok(())
}

pub fn start_remote_mode() -> Result<(), String> {
    write_start_intent(None, true)?;
    notify_or_sync();
    let _ = thread::Builder::new()
        .name("md-keep-awake-mon-off".into())
        .spawn(|| {
            thread::sleep(WaitDuration::from_millis(800));
            let still_remote = lock_intent().is_ok_and(|_lock| {
                let intent = read_canonical_intent(Utc::now());
                intent.user_active && intent.remote_mode
            });
            let shutting_down = OWNER.ctrl.lock().unwrap_or_else(|e| e.into_inner()).shutdown;
            if still_remote && !shutting_down {
                win32::turn_monitor_off();
            }
        });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{mpsc, Arc};

    #[test]
    fn awake_shutdown_concurrent_sync() {
        const TIMEOUT: WaitDuration = WaitDuration::from_secs(5);
        let owner = Arc::new(Owner::new());
        let (stopping_tx, stopping_rx) = mpsc::channel();
        let (finish_tx, finish_rx) = mpsc::channel();
        let worker_owner = Arc::clone(&owner);
        owner.sync(None, move || {
            let ctrl = worker_owner.ctrl.lock().unwrap();
            let (ctrl, _) = worker_owner
                .wake
                .wait_timeout_while(ctrl, TIMEOUT, |ctrl| !ctrl.shutdown)
                .unwrap();
            assert!(ctrl.shutdown);
            drop(ctrl);
            stopping_tx.send(()).unwrap();
            finish_rx.recv_timeout(TIMEOUT).unwrap();
            assert!(worker_owner.ctrl.lock().unwrap().shutdown);
        });

        let (done_tx, done_rx) = mpsc::channel();
        let shutting_down = Arc::clone(&owner);
        let shutdown = thread::spawn(move || {
            shutting_down.shutdown();
            done_tx.send(()).unwrap();
        });
        stopping_rx.recv_timeout(TIMEOUT).unwrap();

        owner.sync(None, || panic!("refresh revived the owner during shutdown"));
        owner.sync(Some(true), || panic!("game override revived the owner during shutdown"));
        {
            let ctrl = owner.ctrl.lock().unwrap();
            assert!(ctrl.shutdown);
            assert!(!ctrl.game_override);
            assert!(ctrl.handle.is_none());
        }
        assert_eq!(done_rx.try_recv(), Err(mpsc::TryRecvError::Empty));
        finish_tx.send(()).unwrap();
        done_rx.recv_timeout(TIMEOUT).unwrap();
        shutdown.join().unwrap();

        owner.sync(None, || panic!("refresh revived the owner after shutdown"));
        assert!(owner.ctrl.lock().unwrap().handle.is_none());

        let (resumed_tx, resumed_rx) = mpsc::channel();
        owner.resume(move || resumed_tx.send(()).unwrap());
        resumed_rx.recv_timeout(TIMEOUT).unwrap();
        owner.shutdown();
    }

    #[test]
    fn parses_stored_until_forever_future_expired_and_invalid() {
        let now = Utc::now();
        let future = now + Duration::minutes(30);
        let past = now - Duration::minutes(5);

        assert_eq!(parse_stored_until(UNTIL_TURNED_OFF, now), StoredUntil::Forever);
        assert_eq!(
            parse_stored_until(&future.to_rfc3339(), now),
            StoredUntil::Active(future)
        );
        assert_eq!(parse_stored_until(&past.to_rfc3339(), now), StoredUntil::Expired);
        assert_eq!(parse_stored_until(&now.to_rfc3339(), now), StoredUntil::Expired);
        assert_eq!(parse_stored_until("not-a-timestamp", now), StoredUntil::Expired);
    }

    #[test]
    fn computes_execution_flags_for_user_remote_game_and_expired() {
        // User keep-awake only
        assert_eq!(compute_execution_flags(true, false, false, false), (true, false));
        assert_eq!(compute_execution_flags(true, false, true, false), (true, true));
        // Remote mode keeps system awake while allowing monitor off
        assert_eq!(compute_execution_flags(true, true, true, false), (true, false));
        assert_eq!(compute_execution_flags(true, true, false, false), (true, false));
        // Game override forces both system and display awake
        assert_eq!(compute_execution_flags(false, false, false, true), (true, true));
        assert_eq!(compute_execution_flags(true, true, false, true), (true, true));
        // Expired / inactive user with no game override
        assert_eq!(compute_execution_flags(false, false, true, false), (false, false));
        assert_eq!(compute_execution_flags(false, true, true, false), (false, false));
    }
}
