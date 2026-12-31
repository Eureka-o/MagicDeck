use super::{is_process_alive, logger, notify_process_exited, Mutex, Ordering, WATCHER_STOP};
use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::System::Threading::{
    CreateEventW, GetProcessTimes, OpenProcess, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
    PROCESS_ACCESS_RIGHTS, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// The owner closes its cancellation event only after the waiter has returned.
struct ExitWatch {
    pid: u32,
    generation: u64,
    expected_created: Option<u64>,
    cancel: isize,
    thread: std::thread::JoinHandle<()>,
}

static WATCH: Mutex<Option<ExitWatch>> = Mutex::new(None);

pub(super) fn process_creation_time(pid: u32) -> Option<u64> {
    if pid <= 4 {
        return None;
    }
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut created = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let result = GetProcessTimes(process, &mut created, &mut exit, &mut kernel, &mut user);
        let _ = CloseHandle(process);
        result.ok()?;
        Some((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
    }
}

fn wait_for_exit(pid: u32, expected_created: Option<u64>, cancel: isize) -> bool {
    let cancel = HANDLE(cancel as *mut _);
    const SYNCHRONIZE: PROCESS_ACCESS_RIGHTS = PROCESS_ACCESS_RIGHTS(0x0010_0000);
    if let Ok(process) = unsafe { OpenProcess(SYNCHRONIZE, false, pid) } {
        if let Some(expected) = expected_created {
            if let Some(actual) = process_creation_time(pid) {
                if actual != expected {
                    unsafe { let _ = CloseHandle(process); }
                    return true;
                }
            }
        }
        // Cancellation wins if shutdown and process exit happen together.
        let result = unsafe { WaitForMultipleObjects(&[cancel, process], false, u32::MAX) };
        unsafe { let _ = CloseHandle(process); }
        if result.0 == WAIT_OBJECT_0.0 + 1 {
            return true;
        }
        if result == WAIT_OBJECT_0 {
            return false;
        }
    }
    // Protected games may deny SYNCHRONIZE. Do not turn an access error into
    // an exit; keep the fallback cancellable while waiting for a definite exit.
    while is_process_alive(pid) {
        if let Some(expected) = expected_created {
            if let Some(actual) = process_creation_time(pid) {
                if actual != expected {
                    return true;
                }
            }
        }
        if unsafe { WaitForSingleObject(cancel, 3000) } != WAIT_TIMEOUT {
            return false;
        }
    }
    true
}

fn cancel_and_join(watch: ExitWatch) {
    let cancel = HANDLE(watch.cancel as *mut _);
    unsafe { let _ = SetEvent(cancel); }
    let _ = watch.thread.join();
    unsafe { let _ = CloseHandle(cancel); }
}

pub(super) fn disarm_game_exit_watch() {
    let mut slot = WATCH.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(watch) = slot.take() {
        cancel_and_join(watch);
    }
}

pub(super) fn arm_game_exit_watch(pid: u32, generation: u64, expected_created: Option<u64>) {
    let mut slot = WATCH.lock().unwrap_or_else(|e| e.into_inner());
    if slot.as_ref().is_some_and(|w| {
        w.pid == pid
            && w.generation == generation
            && w.expected_created == expected_created
            && !w.thread.is_finished()
    }) {
        return;
    }
    if let Some(watch) = slot.take() {
        cancel_and_join(watch);
    }
    if pid <= 4 || WATCHER_STOP.load(Ordering::SeqCst) {
        return;
    }
    let Ok(event) = (unsafe { CreateEventW(None, true, false, None) }) else {
        logger::error("Cannot create game exit cancellation event");
        return;
    };
    let cancel = event.0 as isize;
    match std::thread::Builder::new().name("md-game-exit-watch".into()).spawn(move || {
        if wait_for_exit(pid, expected_created, cancel) {
            notify_process_exited(pid, generation);
        }
    }) {
        Ok(thread) => {
            *slot = Some(ExitWatch {
                pid,
                generation,
                expected_created,
                cancel,
                thread,
            })
        }
        Err(e) => {
            unsafe { let _ = CloseHandle(event); }
            logger::warn(&format!("Game exit watcher unavailable: {e}"));
        }
    }
}
