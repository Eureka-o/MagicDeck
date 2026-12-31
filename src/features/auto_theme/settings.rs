//! User settings only. Available even in a legacy build without the tray
//! feature so backup restore can never plant enabled consent for a future build.
//! No startup calls, location API, system-theme write or timer.
use super::config::Record;
use crate::native::registry;
use std::ptr::{null,null_mut};
use windows_sys::Win32::{Foundation::*,System::{Registry::*,Threading::*}};
pub(crate) const CONFIG:&str="AutoTheme.ConfigV2";
pub(crate) const STATUS:&str="AutoTheme.StatusV1";
const LOCK:&str=r"Local\MagicDeck_AutoThemeConfigApply_v1";
fn wide(s:&str)->Vec<u16>{s.encode_utf16().chain(Some(0)).collect()}
pub(crate) struct Guard(HANDLE);
impl Guard {
    pub(crate) fn acquire(ms:u32)->Option<Self>{
        let h=unsafe{CreateMutexW(null(),0,wide(LOCK).as_ptr())};
        if h.is_null(){return None}
        match unsafe{WaitForSingleObject(h,ms)}{
            WAIT_OBJECT_0|WAIT_ABANDONED=>Some(Self(h)),
            _=>{unsafe{CloseHandle(h);};None}
        }
    }
    pub(crate) fn persist(&self,next:Record)->Result<(),String>{
        registry::write_hkcu_string(registry::H_SUPER_KEY,CONFIG,Some(&next.encode()))?;
        if record()!=Some(next){return Err("Automatic theme configuration readback failed".into())}
        Ok(())
    }
}
impl Drop for Guard{fn drop(&mut self){unsafe{ReleaseMutex(self.0);CloseHandle(self.0);}}}
struct RegKey(HKEY);
impl Drop for RegKey{fn drop(&mut self){unsafe{RegCloseKey(self.0);}}}
/// Distinguish not present (disabled default) from access/error/wrong type.
/// Bound reads; corrupt or unreadable data never becomes an enabled default.
pub(crate) fn record()->Option<Record>{
    let mut k=null_mut();
    let code=unsafe{RegOpenKeyExW(HKEY_CURRENT_USER,wide(registry::H_SUPER_KEY).as_ptr(),0,KEY_QUERY_VALUE,&mut k)};
    if code==ERROR_FILE_NOT_FOUND{return Some(Record::default())}
    if code!=ERROR_SUCCESS{return None}
    let k=RegKey(k);
    let mut buf=[0u16;129];let mut size=std::mem::size_of_val(&buf) as u32;let mut kind=0;
    let code=unsafe{RegQueryValueExW(k.0,wide(CONFIG).as_ptr(),null(),&mut kind,buf.as_mut_ptr().cast(),&mut size)};
    if code==ERROR_FILE_NOT_FOUND{return Some(Record::default())}
    if code!=ERROR_SUCCESS||kind!=REG_SZ||size<2||size%2!=0||size as usize>std::mem::size_of_val(&buf){return None}
    let n=size as usize/2;if buf[n-1]!=0||buf[..n-1].contains(&0){return None}
    Record::decode(&String::from_utf16(&buf[..n-1]).ok()?)
}
/// Explicit Disable all background activity. The persisted user's schedule
/// exists even in a rollback build without the scheduler feature. Disable
/// its consent under the same final-apply mutex before any future upgrade.
pub(crate) fn disable_background()->Result<(),String>{
    let guard=Guard::acquire(30).ok_or("Automatic theme operation in progress; try again")?;
    let old=record().ok_or("Automatic theme configuration could not be read")?;
    let next=old.disabled_for_background().ok_or("Automatic theme configuration revision exhausted")?;
    if next!=old{guard.persist(next)?;}
    drop(guard);
    super::cursor::disable_cursor_background();
    super::notify::clear_pending_action();
    super::notify::dismiss_all_toasts();
    #[cfg(feature="auto-theme-p5")]
    super::tray::notify_disabled_and_wait(old,next)?;
    #[cfg(not(feature="auto-theme-p5"))]
    {
        if record()!=Some(next){return Err("Automatic theme configuration readback failed".into())}
        // This build has no SolarSwitch executor or timer, so never claim
        // a tray cancellation acknowledgement. Notify the existing shared
        // refresh bridge if another supported version is transitioning out.
        let _=crate::native::win32::signal_show_event("Local\\MagicDeckRefresh");
    }
    Ok(())
}
/// Only from explicitly confirmed settings restore. Never honor imported
/// enabled/permission/revision/session metadata. Keep user's schedule choices.
/// One serialized write + verify under the same mutex as tray final apply.
pub(crate) fn restore_backup(raw:&str)->Result<(),String>{
    let imported=Record::decode(raw).ok_or("Invalid automatic theme backup schedule")?;
    let guard=Guard::acquire(30).ok_or("Automatic theme operation in progress; try again")?;
    let old=record().ok_or("Automatic theme configuration could not be read")?;
    let next=old.restore_schedule(imported).ok_or("Automatic theme configuration revision exhausted")?;
    guard.persist(next)?;
    drop(guard);
    #[cfg(feature="auto-theme-p5")]
    super::tray::notify_disabled_and_wait(old,next)?;
    Ok(())
}
