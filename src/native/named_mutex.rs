//! Short cross-process transactions. HANDLE keeps the guard on the acquiring thread.
use super::sys_util::{last_error, wide, Handle};
use windows_sys::Win32::{
    Foundation::{WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::{
        CreateMutexExW, ReleaseMutex, WaitForSingleObject, MUTEX_MODIFY_STATE,
        SYNCHRONIZATION_SYNCHRONIZE,
    },
};

pub(crate) struct Guard(Handle);

impl Guard {
    pub(crate) fn acquire(name: &str, timeout_ms: u32) -> Result<Self, String> {
        Self::try_acquire(name, timeout_ms)?.ok_or_else(|| format!("{name} is busy"))
    }

    pub(crate) fn try_acquire(name: &str, timeout_ms: u32) -> Result<Option<Self>, String> {
        // The tray and the UI can run at different integrity levels. Request only
        // the rights needed for waiting and releasing, including on an existing mutex.
        let handle = Handle(unsafe {
            CreateMutexExW(
                std::ptr::null(), wide(name).as_ptr(), 0,
                SYNCHRONIZATION_SYNCHRONIZE | MUTEX_MODIFY_STATE,
            )
        });
        if handle.0.is_null() {
            return Err(format!("Cannot open {name}: {}", last_error()));
        }
        // Re-read persisted state after acquisition, including after an abandoned owner.
        match unsafe { WaitForSingleObject(handle.0, timeout_ms) } {
            WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Some(Self(handle))),
            WAIT_TIMEOUT => Ok(None),
            _ => Err(format!("Cannot lock {name}: {}", last_error())),
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        unsafe { ReleaseMutex(self.0.0); }
    }
}
