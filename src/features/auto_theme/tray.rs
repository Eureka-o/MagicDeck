//! Recovered P5 stage-gated tray adapter; only tray owner thread executes theme writes.
use super::{settings::{record,Guard,STATUS},config::{Record,Permission},coordinator::{Coordinator,Constraints,Observation,Action,Block,WriteEnd},provider::{apply,Personalize,native::{WindowsTheme,broadcast}},schedule::{evaluate,Location},location::{self,PermissionResult,Cancellation},location_policy,windows_clock::{WindowsClock,now_utc_ms}};
use super::schedule::{Boundary, CivilDate};
use crate::{app::auto_theme::{AutoThemeConfig,PlanReason,ThemeTarget},native::{registry,win32}};
use std::{cell::RefCell,ptr::null,sync::{Mutex,atomic::{AtomicU64,Ordering}},time::Instant};
use windows_sys::Win32::{Foundation::*,Security::*,System::{Threading::*,RemoteDesktop::{ProcessIdToSessionId,WTSGetActiveConsoleSessionId},StationsAndDesktops::*},UI::WindowsAndMessaging::*};
mod coordinates;
pub(crate) use coordinates::RoundedPosition;

const STANDALONE:&str=r"Local\SolarSwitch_SingleInstance_v1";
pub const TIMER_ID:usize=5;pub const LOCATION_READY_MSG:u32=0x0400+19;
fn wide(s:&str)->Vec<u16>{s.encode_utf16().chain(Some(0)).collect()}
struct Handle(HANDLE);impl Drop for Handle{fn drop(&mut self){unsafe{CloseHandle(self.0);}}}
pub fn read_config()->Result<Record,&'static str>{record().ok_or("Invalid automatic theme configuration")}
pub fn save_config(c:AutoThemeConfig)->Result<Record,String>{save_inner(c,None,None)}
pub fn save_config_expected(c:AutoThemeConfig,revision:u64)->Result<Record,String>{save_inner(c,Some(revision),None)}
pub fn save_config_permission_unavailable(c:AutoThemeConfig,revision:u64)->Result<Record,String>{save_inner(c,Some(revision),Some(Permission::Unavailable))}
pub fn save_config_after_permission(r:PermissionResult)->Result<Record,String>{save_inner(r.config,Some(r.revision),Some(r.permission))}
fn save_inner(c:AutoThemeConfig,expected:Option<u64>,p:Option<Permission>)->Result<Record,String>{
 let guard=Guard::acquire(0).ok_or("Theme operation in progress; try again")?;
 let old=record().ok_or("Invalid automatic theme configuration")?;
 if expected.is_some_and(|r|r!=old.revision){return Err("Automatic theme configuration was changed".into())}
 let permission=match p{Some(p)if c.needs_location()=>p,Some(_)=>return Err("Location permission intent expired".into()),None if !c.needs_location()=>Permission::NotRequested,None if old.config.needs_location()=>old.permission,None=>Permission::NotRequested};
 let mut next=old.update_with_permission(c,permission).ok_or("Invalid automatic theme configuration")?;
 if p.is_some()&&next==old{next.revision=old.revision.checked_add(1).ok_or("Configuration revision exhausted")?;}
 guard.persist(next)?;drop(guard);win32::signal_show_event("Local\\MagicDeckRefresh");Ok(next)
}
fn tray_running()->bool{!unsafe{FindWindowW(wide("MagicDeckTrayHost").as_ptr(),null())}.is_null()}
/// Persisted off plus lock invalidates future writes immediately. If it was
/// active and tray exists, require its disabled-revision acknowledgement.
/// One short bounded wait only on explicit disable/restore; no idle poll.
pub(crate) fn notify_disabled_and_wait(old:Record,next:Record)->Result<(),String>{
 if next.config.enabled||record()!=Some(next){return Err("Automatic theme configuration readback failed".into())}
 if !tray_running(){return Ok(())}
 let signalled=win32::signal_show_event("Local\\MagicDeckRefresh");
 if !old.config.enabled&&next.revision==0{return Ok(())} // never-configured default has no status row
 if !signalled&&tray_running(){return Err("Automatic theme is disabled, but tray cancellation was not acknowledged".into())}
 let start=Instant::now();
 loop{
  if record()!=Some(next){return Err("Automatic theme configuration changed after it was disabled".into())}
  if !tray_running()||read_status().is_some_and(|s|s.revision==next.revision&&s.code=="disabled"&&s.next_utc_ms.is_none()){return Ok(())}
  if start.elapsed()>=std::time::Duration::from_millis(750){return Err("Automatic theme is disabled, but tray cancellation was not acknowledged".into())}
  std::thread::sleep(std::time::Duration::from_millis(25));
 }
}
#[derive(Clone, PartialEq, Eq)]
pub struct Status {
    pub revision: u64,
    pub code: String,
    pub reason: String,
    pub next_utc_ms: Option<i64>,
    pub next_target: Option<ThemeTarget>,
    pub(crate) position: Option<RoundedPosition>,
}
fn decode_status(raw:&str)->Option<(u32,Status)>{
 if raw.len()>256{return None}
 let mut a=raw.split(':');let version=a.next()?;if !matches!(version,"2"|"3"){return None}
 let revision=a.next()?.parse().ok()?;let pid:u32=a.next()?.parse().ok()?;
 let code=a.next()?.to_string();let reason=a.next()?.to_string();let next:i64=a.next()?.parse().ok()?;
 if next<0{return None}
 let next_target=if version=="2"{None}else{match a.next()?{
   "none" if next==0=>None,"light" if next>0=>Some(ThemeTarget::Light),"dark" if next>0=>Some(ThemeTarget::Dark),_=>return None
 }};
 if a.next().is_some(){return None}
 Some((pid,Status{revision,code,reason,next_utc_ms:(next>0).then_some(next),next_target,position:None}))
}
pub fn read_status()->Option<Status>{
 let current=record()?;let raw=registry::get_hkcu_string(STATUS)?;let(pid,mut s)=decode_status(&raw)?;
 let host=unsafe{FindWindowW(wide("MagicDeckTrayHost").as_ptr(),null())};let mut live=0;
 if host.is_null()||unsafe{GetWindowThreadProcessId(host,&mut live)}==0||pid!=live||s.revision!=current.revision{return None}
 if current.config.needs_location() && current.permission == Permission::Allowed
     && matches!(s.reason.as_str(), "sun" | "fixed_fallback") {
     s.position = coordinates::read(pid, current.revision);
 }
 Some(s)
}
// The persisted transient status can still be read from previous v2
// process versions without inventing a target. New v3 values include the
// scheduler's exact next target, not a guess based on wall-clock time.
#[cfg(test)]mod status_tests{
 use super::*;
 #[test]
 fn explicit_refresh_requires_an_unchanged_active_solar_schedule() {
    let cfg = AutoThemeConfig { enabled: true,
        strategy: crate::app::auto_theme::Strategy::SunEvents, ..Default::default() };
    let before = Record::default().update_with_permission(cfg, Permission::Allowed).unwrap();
    let retry = Record { revision: before.revision + 1, ..before };
    assert!(refreshing_location(before, retry));
    assert!(!refreshing_location(before, before));
    assert!(!refreshing_location(Record::default(), retry));
    assert!(!refreshing_location(before, retry.disabled_for_background().unwrap()));
    assert!(!refreshing_location(before, Record { enable_epoch: 2, ..retry }));
 }

 #[test]
 fn postpone_runs_from_scheduled_time_including_across_midnight() {
    let minute = 60_000;
    let at = (23*60 + 55) * minute;
    let until = postponed_deadline(at, 60);
    assert_eq!(until, (24*60 + 55) * minute);
    let notify = super::super::notify::NotifyConfig { pre_switch_enabled: false, ..Default::default() };
    assert_eq!(next_wakeup_delay(at, at+8*60*minute, notify, false, Some(until)), Some(3_600_000));
 }

 #[test]
 fn repeated_postpone_stacks_and_caps_until_reset() {
    let day = CivilDate { year: 2026, month: 12, day: 29 };
    let next_day = day.add_days(1).unwrap();
    let hour = 3_600_000;
    let cur_id = SwitchId(day, ThemeTarget::Dark);
    let next_id = SwitchId(next_day, ThemeTarget::Light);

    let (h1, u1, t1) = next_postpone_hold(None, cur_id, 19 * hour, next_id, 31 * hour, 30 * hour, 60);
    assert_eq!((u1, t1), (32 * hour, ThemeTarget::Light));

    let (h2, u2, t2) = next_postpone_hold(Some(h1), cur_id, 19 * hour, next_id, 31 * hour, 30 * hour, 60);
    assert_eq!((u2, t2), (33 * hour, ThemeTarget::Light));

    // Once past original boundary during postpone, stacking still advances the active postponed switch
    // without crossing the next opposite boundary.
    let later_next_id = SwitchId(next_day, ThemeTarget::Dark);
    let (_, u3, t3) = next_postpone_hold(
        Some(h2),
        next_id,
        31 * hour,
        later_next_id,
        43 * hour,
        31 * hour + 10 * 60_000,
        60,
    );
    assert_eq!((u3, t3), (34 * hour, ThemeTarget::Light));
 }

  #[test]
  fn temporary_actions_follow_one_local_switch_even_if_solar_times_shift() {
      let day = CivilDate { year: 2026, month: 12, day: 29 };
      let dawn = SwitchId(day, ThemeTarget::Light);
      let sunset = SwitchId(day, ThemeTarget::Dark);
      let next_dawn = SwitchId(day.add_days(1).unwrap(), ThemeTarget::Light);
      let next_sunset = SwitchId(next_dawn.0, ThemeTarget::Dark);
      let skipped = Hold::Skip(sunset);
      assert!(skipped.active(dawn, sunset, 700));
      assert!(skipped.active(sunset, next_dawn, 1901));
      assert!(!skipped.active(next_dawn, next_sunset, 3100));
      assert!(!skipped.suppresses_reminder(next_dawn));
      let early = Hold::Early(sunset);
      assert!(early.active(dawn, sunset, 700));
      assert!(!early.active(sunset, next_dawn, 1901));
      let delayed = Hold::Postpone(sunset, 2000);
      assert!(delayed.active(dawn, sunset, 1800));
      assert!(delayed.active(sunset, next_dawn, 1959));
      assert!(!delayed.active(sunset, next_dawn, 2000));
      // A subsequent switch within the hour supersedes this one.
      assert!(!delayed.active(next_dawn, next_sunset, 1930));
  }

  #[test]
  fn skipping_one_event_does_not_hide_the_next_reminder() {
      let at = 19 * 3_600_000;
      let next = at + 30 * 60_000;
      let cfg = super::super::notify::NotifyConfig { minutes_before: 10, ..Default::default() };
      assert_eq!(next_wakeup_delay(at, next, cfg, false, None), Some(20 * 60_000));
      assert_eq!(next_wakeup_delay(at, next, cfg, true, None), Some(30 * 60_000));
  }

 #[test]fn old_status_and_next_target_decode_without_guessing(){
   let(_,old)=decode_status("2:7:12:applied:fixed:1700000000000").unwrap();assert_eq!(old.next_target,None);
   let(pid,new)=decode_status("3:7:12:applied:fixed:1700000000000:dark").unwrap();assert_eq!((pid,new.revision,new.next_target),(12,7,Some(ThemeTarget::Dark)));
   assert_eq!(decode_status("3:7:12:disabled:none:0:none").unwrap().1.next_utc_ms,None);
   assert!(decode_status("3:7:12:applied:fixed:1700000000000:none").is_none());
   assert!(decode_status("3:7:12:disabled:none:0:light").is_none());
   assert!(decode_status("3:7:12:applied:fixed:1700000000000:bogus").is_none());
 }
}
fn standalone()->Option<bool>{let h=unsafe{OpenMutexW(0x0010_0000,0,wide(STANDALONE).as_ptr())};if !h.is_null(){drop(Handle(h));return Some(true)}match unsafe{GetLastError()}{ERROR_FILE_NOT_FOUND=>Some(false),ERROR_ACCESS_DENIED=>Some(true),_=>None}}
fn unlocked()->Option<bool>{
 let mut mine=0;let active=unsafe{WTSGetActiveConsoleSessionId()};if active==u32::MAX||unsafe{ProcessIdToSessionId(std::process::id(),&mut mine)}==0{return None}if active!=mine{return Some(false)}
 let h=unsafe{OpenInputDesktop(0,0,DESKTOP_READOBJECTS)};if h.is_null(){return None}
 let mut buf=[0u16;128];let mut needed=0;let ok=unsafe{GetUserObjectInformationW(h,UOI_NAME,buf.as_mut_ptr().cast(),(buf.len()*2)as u32,&mut needed)};unsafe{CloseDesktop(h);}
 if ok==0{return None}let end=buf.iter().position(|&c|c==0)?;Some(String::from_utf16_lossy(&buf[..end]).eq_ignore_ascii_case("Default"))
}
fn token_user(process:HANDLE)->Option<(Handle,Vec<usize>)>{
 let mut h=std::ptr::null_mut();if unsafe{OpenProcessToken(process,TOKEN_QUERY,&mut h)}==0{return None}let h=Handle(h);let mut size=0;unsafe{GetTokenInformation(h.0,TokenUser,std::ptr::null_mut(),0,&mut size);}
 if size==0||size>65536{return None}let mut data=vec![0usize;(size as usize+std::mem::size_of::<usize>()-1)/std::mem::size_of::<usize>()];
 if unsafe{GetTokenInformation(h.0,TokenUser,data.as_mut_ptr().cast(),size,&mut size)}==0{return None}Some((h,data))
}
fn same_shell_user()->Option<bool>{let mut pid=0;let shell=unsafe{GetShellWindow()};if shell.is_null()||unsafe{GetWindowThreadProcessId(shell,&mut pid)}==0||pid==0{return None}
 let process=unsafe{OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION,0,pid)};if process.is_null(){return None}let process=Handle(process);
 let(_h,a)=token_user(unsafe{GetCurrentProcess()})?;let(_h,b)=token_user(process.0)?;
 let a=unsafe{&*(a.as_ptr().cast::<TOKEN_USER>())}.User.Sid;let b=unsafe{&*(b.as_ptr().cast::<TOKEN_USER>())}.User.Sid;
 if a.is_null()||b.is_null(){return None}Some(unsafe{EqualSid(a,b)}!=0)
}
fn constraints()->Constraints{Constraints{locked:match(unlocked(),same_shell_user()){(Some(true),Some(true))=>Some(false),(Some(false),_)|(_,Some(false))=>Some(true),_=>None},game_active:crate::features::app_profiles::auto_theme_game_active(),standalone_running:standalone()}}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]pub enum Event{Startup,ConfigOrRefresh,GameChanged,ClockChanged,Resume,Suspend,Locked,Unlocked,SessionChanged,ThemeChanged,Boundary,ExplorerReady,LocationComplete,Exit}
#[derive(Default)]struct State{
 c:Coordinator,record:Record,previous:Option<Observation>,status:Option<String>,game:Option<bool>,
 cursor_cfg:super::cursor::CursorConfig,notify_cfg:super::notify::NotifyConfig,
 notified_boundary_ms: Option<i64>, manual_notified_until_ms: Option<i64>,
 hold: Option<Hold>,
 shared_fix: Option<coordinates::SharedFix>,
 busy_retry:bool,attempt:Option<Instant>,fix:Option<Location>,pending:Option<(u64,Cancellation)>,seq:u64,manual_pending:bool,locked:bool,suspended:bool
}
thread_local!{static STATE:RefCell<State>=RefCell::new(State::default());}
struct Completion{id:u64,revision:u64,loc:Location}
static COMPLETION:Mutex<Option<Completion>>=Mutex::new(None);static ACTIVE:AtomicU64=AtomicU64::new(0);
fn cancel(s:&mut State){ACTIVE.store(0,Ordering::SeqCst);if let Some((_,c))=s.pending.take(){c.cancel()}s.attempt=None;s.fix=None;s.shared_fix=None;if let Ok(mut q)=COMPLETION.lock(){*q=None}}
fn clear(s: &mut State) {
    cancel(s);
    s.manual_pending = false;
    s.notified_boundary_ms = None;
    s.hold = None;
    s.manual_notified_until_ms = None;
}
fn receive(s: &mut State) {
    let Ok(mut queue) = COMPLETION.lock() else { return };
    let Some(r) = queue.take() else { return };
    if !location_policy::accepts_completion(
        s.pending.as_ref().map(|p| p.0), s.record.revision, r.id, r.revision,
    ) {
        return;
    }
    ACTIVE.store(0, Ordering::SeqCst);
    s.pending.take();
    drop(queue);
    s.fix = Some(r.loc);
    s.shared_fix = match r.loc {
        Location::Verified(point) => coordinates::SharedFix::publish(r.revision, point),
        _ => None,
    };
}
// A new revision of the same enabled solar schedule acknowledges an explicit
// permission retry/refresh. Keep any manual choice, skip or postponement.
fn refreshing_location(before: Record, next: Record) -> bool {
    next.config.needs_location() && before.config == next.config
        && before.enable_epoch == next.enable_epoch && next.revision > before.revision
}

fn loc(s:&mut State,hwnd:isize,event:Event,can:bool,fresh:bool)->Option<Location>{
 if !s.record.config.needs_location(){return Some(Location::Unavailable)}
 match s.record.permission{Permission::Denied=>return Some(Location::Denied),Permission::NotRequested|Permission::Unavailable=>return Some(Location::Unavailable),Permission::Allowed=>{}}
 if event==Event::LocationComplete{receive(s)}
 if s.pending.is_some()&&!can{cancel(s)}
 if s.pending.is_some(){return None}
 if matches!(s.fix,Some(Location::Denied)){return Some(Location::Denied)}
 let age=s.attempt.map(|t|t.elapsed().as_secs());
 let trigger=matches!(event,Event::Startup|Event::Resume|Event::ClockChanged|Event::Boundary|Event::Unlocked|Event::SessionChanged|Event::ExplorerReady|Event::ConfigOrRefresh);
 if location_policy::refresh_due(can,trigger,age){s.attempt=Some(Instant::now());s.fix=None;s.shared_fix=None;let Some(id)=s.seq.checked_add(1)else{return Some(Location::Unavailable)};s.seq=id;let revision=s.record.revision;ACTIVE.store(id,Ordering::SeqCst);
 if let Ok(c)=location::request_fix(fresh,move|loc|{if let Ok(mut q)=COMPLETION.lock(){if ACTIVE.load(Ordering::SeqCst)!=id{return}*q=Some(Completion{id,revision,loc});}unsafe{let _=PostMessageW(hwnd as HWND,LOCATION_READY_MSG,0,0);}}){s.pending=Some((id,c));return None}
 ACTIVE.store(0,Ordering::SeqCst);s.fix=Some(Location::Unavailable);
 }
 if !location_policy::cache_fresh(age){s.fix=None;s.shared_fix=None;}Some(s.fix.unwrap_or(Location::Unavailable))
}
fn status(s:&mut State,code:&str,reason:&str,next:i64,target:Option<ThemeTarget>){
 let target=match target{Some(ThemeTarget::Light) if next>0=>"light",Some(ThemeTarget::Dark) if next>0=>"dark",_ if next==0=>"none",_=>return};
 let m=format!("3:{}:{}:{code}:{reason}:{next}:{target}",s.record.revision,std::process::id());if s.status.as_ref()==Some(&m){return}
 if registry::write_hkcu_string(registry::H_SUPER_KEY,STATUS,Some(&m)).is_ok(){s.status=Some(m);win32::signal_show_event("Local\\MagicDeckUiRefresh");}
}
fn block(b:Block)->&'static str{match b{Block::Disabled=>"disabled",Block::Stale=>"stale",Block::UnknownState|Block::ReadUnavailable=>"unavailable",Block::Locked=>"locked",Block::Gaming=>"gaming",Block::StandaloneConflict=>"conflict",Block::ManualUntil(_)=>"manual",Block::AlreadyTarget=>"aligned",Block::InFlight=>"busy",Block::AlreadyAttempted=>"partial"}}
fn next_wakeup_delay(now: i64, next_boundary: i64, notify_cfg: super::notify::NotifyConfig,
                     suppress_reminder: bool, postponed_until: Option<i64>) -> Option<u32> {
 let mut wake=next_boundary;
 if let Some(until)=postponed_until{if until>now&&until<wake{wake=until}}
 if notify_cfg.pre_switch_enabled && !suppress_reminder {
  let pre_at=super::notify::pre_switch_notify_at_ms(next_boundary,notify_cfg.minutes_before);
  if pre_at>now&&pre_at<wake{wake=pre_at}
 }
 u32::try_from(wake.saturating_sub(now).max(10)).ok()
}
const MAX_POSTPONE_MS: i64 = 12 * 3_600_000;

fn postponed_deadline(boundary: i64, minutes: u16) -> i64 {
    boundary.saturating_add(i64::from(minutes.clamp(1, 240)) * 60_000)
}

fn next_postpone_hold(
    existing: Option<Hold>,
    cur_id: SwitchId,
    cur_ms: i64,
    next_id: SwitchId,
    next_ms: i64,
    now: i64,
    mins: u16,
) -> (Hold, i64, ThemeTarget) {
    let (target_id, base, cap) = match existing {
        Some(Hold::Postpone(id, prev)) if id == cur_id => {
            let max_cap = cur_ms.saturating_add(MAX_POSTPONE_MS).min(next_ms);
            (id, prev.max(now), max_cap)
        }
        Some(Hold::Postpone(id, prev)) if id == next_id => {
            let max_cap = next_ms.saturating_add(MAX_POSTPONE_MS);
            (id, prev.max(next_ms), max_cap)
        }
        _ => (next_id, next_ms, next_ms.saturating_add(MAX_POSTPONE_MS)),
    };
    let until = postponed_deadline(base, mins).min(cap);
    (Hold::Postpone(target_id, until), until, target_id.1)
}

// A fresh solar fix can move a boundary by seconds. Identify the switch by
// local date and direction so a skip still holds once it becomes current.
#[derive(Clone, Copy, PartialEq, Eq)]
struct SwitchId(CivilDate, ThemeTarget);

impl From<Boundary> for SwitchId {
    fn from(b: Boundary) -> Self { Self(b.civil_date, b.target) }
}

#[derive(Clone, Copy)]
enum Hold {
    Skip(SwitchId),
    Postpone(SwitchId, i64),
    Early(SwitchId),
}

impl Hold {
    fn active(self, current: SwitchId, next: SwitchId, now: i64) -> bool {
        match self {
            Self::Skip(id) => id == next || id == current,
            Self::Postpone(id, until) => now < until && (id == next || id == current),
            Self::Early(id) => id == next,
        }
    }

    fn suppresses_reminder(self, next: SwitchId) -> bool {
        match self {
            Self::Skip(id) | Self::Postpone(id, _) | Self::Early(id) => id == next,
        }
    }

    fn deadline(self) -> Option<i64> {
        if let Self::Postpone(_, until) = self { Some(until) } else { None }
    }
}

fn tick(s:&mut State,hwnd:isize,event:Event)->(Option<u32>,bool){
 use super::{cursor,notify::{self,ToastAction}};
 match event{Event::Exit=>{clear(s);if s.record.config.enabled{status(s,"stopped","none",0,None)}return(None,false)},Event::Suspend=>{s.suspended=true;cancel(s);return(None,false)},Event::Resume=>s.suspended=false,Event::Locked=>s.locked=true,Event::Unlocked=>s.locked=false,_=>{}}
 if s.suspended{return(None,false)}
 let Some(r)=record()else{let _=s.c.adopt_config(Default::default());clear(s);s.previous=None;notify::clear_pending_action();status(s,"invalid","none",0,None);return(None,false)};
 let next_cursor=cursor::read_cursor_config();
 let next_notify=notify::read_notify_config();
 let cursor_changed=next_cursor!=s.cursor_cfg;
 s.cursor_cfg=next_cursor;s.notify_cfg=next_notify;
 let before=s.record;let changed=r!=before;
 if r.enable_epoch!=before.enable_epoch{let _=s.c.adopt_config(Default::default());}
 s.record=r;if s.c.adopt_config(r.config).is_err(){return(None,false)}
 if !r.config.enabled{
  let dismiss_toasts=before.config.enabled||notify::has_potentially_active_toasts();
  clear(s);s.previous=None;notify::clear_pending_action();
  if dismiss_toasts{notify::dismiss_all_toasts();}
  unsafe{let _=KillTimer(hwnd as HWND,TIMER_ID);}
  if changed||before.config.enabled{status(s,"disabled","none",0,None)}
  return(None,false)
 }
 let fresh = refreshing_location(before, r);
 if fresh {
    cancel(s);
 } else if changed {
    clear(s);
    s.previous=None;
    notify::ensure_registration();
 }
 let Some(_g)=Guard::acquire(30)else{status(s,"busy","none",0,None);if !s.busy_retry{s.busy_retry=true;return(Some(100),false)}return(None,false)};
 s.busy_retry=false;if record()!=Some(r){return(None,false)}
 let(Ok(clock),Ok(now))=(WindowsClock::capture(),now_utc_ms())else{status(s,"unavailable","none",0,None);return(None,false)};
 let mut con=constraints();if s.locked{con.locked=Some(true)}s.game=con.game_active;s.c.update_constraints(con);
 let mut p=WindowsTheme;let actual=p.read();
 let theme_changed_externally=!changed&&actual.apps.is_some()&&actual.system.is_some()&&s.previous.is_some_and(|old|old!=actual);
 if actual.apps.is_some()&&actual.system.is_some(){s.previous=Some(actual)}
 let can=con.locked==Some(false)&&con.game_active==Some(false)&&con.standalone_running==Some(false)&&!s.c.is_conflict_latched();
 let Some(l)=loc(s,hwnd,event,can,fresh)else{status(s,"locating","none",0,None);return(None,false)};
 let Ok(Some(plan))=evaluate(r.config,now,l,&clock)else{status(s,"unavailable","none",0,None);return(None,false)};
 let reason=if plan.fallback.is_some(){"fixed_fallback"}else if plan.reason==PlanReason::VerifiedSunEvents{"sun"}else{"fixed"};
 let next = SwitchId::from(plan.next);
 if can {
     s.hold = s.hold.filter(|hold| hold.active(plan.current.into(), next, now));
 }
 if s.hold.is_some() {
     s.manual_pending = false;
 } else if theme_changed_externally {
     s.manual_pending = true;
 }
 let suppress = |s: &State| s.hold.is_some_and(|hold| hold.suppresses_reminder(next));
 let delay = |s: &State| next_wakeup_delay(
     now_utc_ms().unwrap_or(now), plan.next.utc_ms, s.notify_cfg,
     suppress(s) || s.notified_boundary_ms == Some(plan.next.utc_ms),
     s.hold.and_then(Hold::deadline),
 );
 let scheduled = notify::ActionTarget { revision: r.revision, at_ms: plan.next.utc_ms };
 if can {
  // Do not consume a click until the plan and lock have both been acquired.
  let displayed = notify::ActionTarget {
      at_ms: s.hold.and_then(Hold::deadline).unwrap_or(plan.next.utc_ms),
      ..scheduled
  };
  if let Some(action) = notify::take_pending_action(now, plan.current.utc_ms, displayed) {
   match action{
    ToastAction::PostponeMinutes(mins)=>{
     // "Postpone" moves the scheduled switch, even when clicked well in advance,
     // and stacks cleanly if clicked again until reset.
     let (hold, until, target) = next_postpone_hold(
      s.hold,
      plan.current.into(),
      plan.current.utc_ms,
      next,
      plan.next.utc_ms,
      now,
      mins,
     );
     s.hold = Some(hold);
     s.manual_pending = false;
     notify::dismiss_pre_switch_toast();
     status(s,"postponed",reason,until,Some(target));
     return(delay(s),false);
    }
    ToastAction::SkipCurrent=>{
     s.hold = Some(Hold::Skip(next));
     s.manual_pending = false;
     notify::dismiss_pre_switch_toast();
     status(s,"skipped",reason,plan.next.utc_ms,Some(plan.next.target));
     return(delay(s),false);
    }
    ToastAction::RestoreAuto=>{
     if s.hold.take().is_some() {
         s.notified_boundary_ms = None;
     }
     s.manual_notified_until_ms = None;
     s.manual_pending = false;
     s.c.clear_manual_and_attempt();
     notify::dismiss_manual_change_toast();
    }
    ToastAction::SwitchNow=>{
     let target=if actual.matches(plan.current.target){plan.next.target}else{plan.current.target};
     let result=apply(&mut p,actual,target);
     s.previous=(result.actual.apps.is_some()&&result.actual.system.is_some()).then_some(result.actual);
     s.manual_pending=false;
     s.c.clear_manual_and_attempt();
     let early = result.success && target == plan.next.target;
     s.hold = early.then_some(Hold::Early(next));
     if early { s.notified_boundary_ms = Some(plan.next.utc_ms); }
     let mut any_changed=result.changed;
     if result.success{any_changed|=cursor::sync_cursor_for_target(target,&s.cursor_cfg);}
     notify::dismiss_all_toasts();
     let code = if early { "early" } else if result.success { "applied" } else { "partial" };
     status(s,code,reason,plan.next.utc_ms,Some(plan.next.target));
     return(delay(s),any_changed);
    }
   }
  }
  if !suppress(s) {
      if let Some(mins_left) = notify::should_fire_pre_switch(
          s.notify_cfg.pre_switch_enabled, s.notify_cfg.minutes_before, now,
          plan.next.utc_ms, s.notified_boundary_ms, None, None,
      ) {
          s.notified_boundary_ms = Some(plan.next.utc_ms);
          let with_cursors = s.cursor_cfg.enabled && !s.cursor_cfg.scheme_for(plan.next.target).is_empty();
          notify::show_pre_switch_toast(plan.next.target, mins_left, scheduled, with_cursors);
      }
  }
  if let Some(hold) = s.hold {
      s.manual_pending = false;
      let (code, at, target) = match hold {
          Hold::Postpone(id, until) => ("postponed", until, id.1),
          Hold::Skip(_) => ("skipped", plan.next.utc_ms, plan.next.target),
          Hold::Early(_) => ("early", plan.next.utc_ms, plan.next.target),
      };
      status(s, code, reason, at, Some(target));
      return (delay(s), false);
  }
 }
 let Some(t)=s.c.begin_plan()else{return(None,false)};
 if s.manual_pending{
  let noted=s.c.observed_theme_change(t,plan,now,true,false);
  s.manual_pending=false;
  if noted&&can&&s.notify_cfg.manual_change_enabled&&s.manual_notified_until_ms!=Some(plan.next.utc_ms){
   if let Some(applied_theme)=actual.apps.or(actual.system){
    s.manual_notified_until_ms=Some(plan.next.utc_ms);
    notify::show_manual_change_toast(applied_theme,scheduled);
   }
  }
 }
 if matches!(event,Event::ClockChanged|Event::ThemeChanged|Event::LocationComplete){s.c.time_changed(t,plan,now)}
 match s.c.consider(t,plan,now,actual){
 Action::Keep(b)=>{
  let mut cursor_now=false;
  if b==Block::AlreadyTarget&&can&&(cursor_changed||event==Event::Startup||event==Event::ConfigOrRefresh||event==Event::Boundary||event==Event::Unlocked){
   cursor_now=cursor::sync_cursor_for_target(plan.current.target,&s.cursor_cfg);
  }
  status(s,block(b),reason,plan.next.utc_ms,Some(plan.next.target));(delay(s),cursor_now)
 },
 Action::Propose(permit)=>{
 let mut con=constraints();if s.locked||s.suspended{con.locked=Some(true)}s.c.update_constraints(con);
 let before=p.read();if record()!=Some(r){s.c.abandon(permit);return(None,false)}
 let Ok(now)=now_utc_ms()else{s.c.abandon(permit);status(s,"unavailable",reason,plan.next.utc_ms,Some(plan.next.target));return(delay(s),false)};
 match s.c.authorize_write(permit,now,before){
 Ok(target)=>{
  let result=apply(&mut p,before,target);
  s.previous=(result.actual.apps.is_some()&&result.actual.system.is_some()).then_some(result.actual);
  let mut cursor_changed_now=false;
  if result.success{cursor_changed_now=cursor::sync_cursor_for_target(target,&s.cursor_cfg);notify::dismiss_pre_switch_toast();}
  let end=s.c.finish(permit,result.success,result.actual);
  status(s,if end==WriteEnd::Applied{"applied"}else{"partial"},reason,plan.next.utc_ms,Some(plan.next.target));
  (delay(s),result.changed||cursor_changed_now)
 },
 Err(b)=>{s.c.abandon(permit);status(s,block(b),reason,plan.next.utc_ms,Some(plan.next.target));(delay(s),false)}
 }
 }}
}
struct Notify{running:bool,pending:bool}static NOTIFY:Mutex<Notify>=Mutex::new(Notify{running:false,pending:false});
fn notify(){let Ok(mut q)=NOTIFY.lock()else{return};if q.running{q.pending=true;return}q.running=true;
 if std::thread::Builder::new().name("md-theme-notify".into()).spawn(||loop{if !broadcast(){crate::maintenance::logger::info("Automatic theme notification timed out");}win32::signal_show_event("Local\\MagicDeckUiRefresh");let Ok(mut q)=NOTIFY.lock()else{break};if q.pending{q.pending=false;continue}q.running=false;break}).is_err(){q.running=false;win32::signal_show_event("Local\\MagicDeckUiRefresh");}}
pub fn event(hwnd:windows::Win32::Foundation::HWND,event:Event){
 use windows::Win32::UI::WindowsAndMessaging::{KillTimer,SetTimer};
 let outcome=STATE.with(|c|{
  let mut s=c.borrow_mut();
  let has_pending=registry::read_hkcu_string(registry::H_SUPER_KEY,super::notify::KEY_PENDING_ACTION).is_some();
  let disabled_idle_event=matches!(
   event,
   Event::ThemeChanged
    | Event::ClockChanged
    | Event::Resume
    | Event::Unlocked
    | Event::SessionChanged
    | Event::ExplorerReady
    | Event::GameChanged
    | Event::ConfigOrRefresh
  );
  if event==Event::Resume{s.suspended=false;}
  if event==Event::Unlocked{s.locked=false;}
  if disabled_idle_event&&!s.record.config.enabled&&!has_pending&&!super::notify::has_potentially_active_toasts()&&record()==Some(s.record){return None}
  let cur_changed=super::cursor::read_cursor_config()!=s.cursor_cfg;
  let notify_changed=super::notify::read_notify_config()!=s.notify_cfg;
  if event==Event::ConfigOrRefresh&&!has_pending&&!cur_changed&&!notify_changed&&record()==Some(s.record)&&(!s.record.config.enabled||crate::features::app_profiles::auto_theme_game_active()==s.game){return None}
  if event==Event::GameChanged&&(!s.record.config.enabled||crate::features::app_profiles::auto_theme_game_active()==s.game){return None}
  Some(tick(&mut s,hwnd.0 as isize,event))
 });
 let Some((delay,changed))=outcome else{return};let _=unsafe{KillTimer(hwnd,TIMER_ID)};if let Some(ms)=delay{if unsafe{SetTimer(hwnd,TIMER_ID,ms.max(10),None)}==0{crate::maintenance::logger::error("Automatic theme next-boundary timer could not be armed");}}
 if changed{notify()}
}
