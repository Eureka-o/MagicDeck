//! Main-window liveness and raw native handle, without any UI framework type.
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

static MAIN_OPEN: AtomicBool = AtomicBool::new(false);
static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);

pub fn set_main_open(open: bool) {
    if !open { MAIN_HWND.store(0, Ordering::Release); }
    MAIN_OPEN.store(open, Ordering::Release);
}
pub fn set_main_hwnd(hwnd: isize) {
    if MAIN_OPEN.load(Ordering::Acquire) {
        MAIN_HWND.store(hwnd, Ordering::Release);
    }
}
pub fn main_open() -> bool { MAIN_OPEN.load(Ordering::Acquire) }
pub fn main_hwnd() -> isize { MAIN_HWND.load(Ordering::Acquire) }

/// Restore a live, same-process native window if one has been registered.
pub fn focus_main_window() {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowThreadProcessId, IsWindow, IsIconic, ShowWindow, SW_RESTORE,
    };
    let raw = main_hwnd();
    if !main_open() || raw == 0 { return; }
    let hwnd = HWND(raw as *mut _);
    let mut pid = 0;
    unsafe {
        if !IsWindow(hwnd).as_bool() { return; }
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid != GetCurrentProcessId() { return; }
        if IsIconic(hwnd).as_bool() { let _ = ShowWindow(hwnd, SW_RESTORE); }
    }
    crate::native::win32::focus_hwnd(raw);
}
