//! Reconstructed pure schedule authorization. No IO.
use super::schedule::{Schedule,Boundary};
use crate::app::auto_theme::{AutoThemeConfig,AutoThemeModel,PlanReason,ScheduleToken,ThemeTarget,Strategy};
#[derive(Debug,Clone,Copy,Default,PartialEq,Eq)]pub struct Constraints{pub locked:Option<bool>,pub game_active:Option<bool>,pub standalone_running:Option<bool>}
#[derive(Debug,Clone,Copy,Default,PartialEq,Eq)]pub struct Observation{pub apps:Option<ThemeTarget>,pub system:Option<ThemeTarget>}
impl Observation{fn complete(self)->bool{self.apps.is_some()&&self.system.is_some()}pub fn matches(self,t:ThemeTarget)->bool{self.apps==Some(t)&&self.system==Some(t)}}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]pub enum Block{Disabled,Stale,UnknownState,Locked,Gaming,StandaloneConflict,ManualUntil(i64),ReadUnavailable,AlreadyTarget,InFlight,AlreadyAttempted}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]struct Cycle{current:Boundary,reason:PlanReason}
impl From<Schedule> for Cycle{fn from(p:Schedule)->Self{Self{current:p.current,reason:p.reason}}}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]pub struct WritePermit{id:u64,token:ScheduleToken,plan:Schedule,observed:Observation}
impl WritePermit{pub fn target(self)->ThemeTarget{self.plan.current.target}}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]pub enum Action{Keep(Block),Propose(WritePermit)}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]pub enum WriteEnd{Ignored,Applied,FailedOrPartial,Abandoned}
#[derive(Default)]pub struct Coordinator{model:AutoThemeModel,c:Constraints,conflict:bool,manual_until:Option<i64>,attempted:Option<Cycle>,pending:Option<(WritePermit,bool)>,seq:u64}
impl Coordinator{
 pub fn config(&self)->AutoThemeConfig{self.model.config()}
 pub fn adopt_config(&mut self,c:AutoThemeConfig)->Result<bool,&'static str>{
 let old=self.config();let changed=self.model.adopt_config(c)?;if changed{self.manual_until=None;self.attempted=None;if !c.enabled||!old.enabled{self.conflict=false;}if c.enabled&&self.c.standalone_running==Some(true){self.conflict=true;}}Ok(changed)}
 pub fn begin_plan(&mut self)->Option<ScheduleToken>{self.model.begin_plan()}
 pub fn accepts(&self,t:ScheduleToken)->bool{self.model.accepts(t)}
 pub fn update_constraints(&mut self,c:Constraints){self.c=c;if self.config().enabled&&c.standalone_running==Some(true){self.conflict=true;}}
 pub fn is_conflict_latched(&self)->bool{self.conflict}
 fn current(&self,t:ScheduleToken,p:Schedule,now:i64)->Result<(),Block>{
 if !self.config().enabled{return Err(Block::Disabled)}
 if !self.accepts(t)||p.current.utc_ms>now||p.next.utc_ms<=now||(self.config().strategy==Strategy::Fixed)!=(p.reason==PlanReason::FixedSchedule){return Err(Block::Stale)}Ok(())}
 fn available(&mut self,now:i64)->Result<(),Block>{
 if self.conflict||self.c.standalone_running==Some(true){return Err(Block::StandaloneConflict)}
 if self.c.locked==Some(true){return Err(Block::Locked)}
 if self.c.game_active==Some(true){return Err(Block::Gaming)}
 if self.c.locked!=Some(false)||self.c.game_active!=Some(false)||self.c.standalone_running!=Some(false){return Err(Block::UnknownState)}
 if let Some(t)=self.manual_until{if now<t{return Err(Block::ManualUntil(t))}self.manual_until=None;}Ok(())
 }
 pub fn observed_theme_change(&mut self,t:ScheduleToken,p:Schedule,now:i64,changed:bool,own:bool)->bool{
 if !changed||own||self.current(t,p,now).is_err(){return false}self.manual_until=Some(p.next.utc_ms);true}
 pub fn time_changed(&mut self,t:ScheduleToken,p:Schedule,now:i64){if self.current(t,p,now).is_ok()&&self.manual_until.is_some_and(|x|now<x){self.manual_until=Some(p.next.utc_ms)}}
 pub fn consider(&mut self,t:ScheduleToken,p:Schedule,now:i64,o:Observation)->Action{
 if let Err(b)=self.current(t,p,now).and_then(|_|self.available(now)){return Action::Keep(b)}
 if self.pending.is_some(){return Action::Keep(Block::InFlight)}
 if !o.complete(){return Action::Keep(Block::ReadUnavailable)}
 if o.matches(p.current.target){return Action::Keep(Block::AlreadyTarget)}
 if self.attempted==Some(p.into()){return Action::Keep(Block::AlreadyAttempted)}
 let Some(id)=self.seq.checked_add(1)else{return Action::Keep(Block::Stale)};self.seq=id;
 let permit=WritePermit{id,token:t,plan:p,observed:o};self.pending=Some((permit,false));Action::Propose(permit)
 }
 pub fn authorize_write(&mut self,p:WritePermit,now:i64,o:Observation)->Result<ThemeTarget,Block>{
 if self.pending!=Some((p,false)){return Err(Block::InFlight)}
 self.current(p.token,p.plan,now)?;self.available(now)?;
 if !o.complete(){return Err(Block::ReadUnavailable)}
 if o!=p.observed{self.manual_until=Some(p.plan.next.utc_ms);return Err(Block::ManualUntil(p.plan.next.utc_ms))}
 if o.matches(p.target()){return Err(Block::AlreadyTarget)}
 if self.attempted==Some(p.plan.into()){return Err(Block::AlreadyAttempted)}
 self.pending=Some((p,true));self.attempted=Some(p.plan.into());Ok(p.target())
 }
 pub fn abandon(&mut self,p:WritePermit)->WriteEnd{if self.pending==Some((p,false)){self.pending=None;WriteEnd::Abandoned}else{WriteEnd::Ignored}}
 pub fn finish(&mut self,p:WritePermit,ok:bool,a:Observation)->WriteEnd{if self.pending!=Some((p,true)){return WriteEnd::Ignored}self.pending=None;if !self.accepts(p.token){return WriteEnd::Ignored}if ok&&a.matches(p.target()){WriteEnd::Applied}else{WriteEnd::FailedOrPartial}}
 pub fn is_in_flight(&self)->bool{self.pending.is_some()}
 pub fn clear_manual_and_attempt(&mut self){self.manual_until=None;self.attempted=None;}
}
#[cfg(test)]mod tests{use super::*;#[test]fn disabled_and_stale(){let mut c=Coordinator::default();assert!(c.begin_plan().is_none());c.adopt_config(AutoThemeConfig{enabled:true,..Default::default()}).unwrap();let old=c.begin_plan().unwrap();assert!(c.accepts(old));c.adopt_config(Default::default()).unwrap();assert!(!c.accepts(old));}
#[test]fn conflict_latch(){let mut c=Coordinator::default();let enabled=AutoThemeConfig{enabled:true,..Default::default()};c.adopt_config(enabled).unwrap();c.update_constraints(Constraints{standalone_running:Some(true),..Default::default()});assert!(c.is_conflict_latched());c.update_constraints(Constraints{standalone_running:Some(false),..Default::default()});assert!(c.is_conflict_latched());c.adopt_config(Default::default()).unwrap();c.adopt_config(enabled).unwrap();assert!(!c.is_conflict_latched());}}

#[cfg(test)]mod recovery_acceptance{
use super::*;use super::super::schedule::{evaluate,CivilDate,CivilClock,Location,LocalMapping,ScheduleError};
struct Clock;impl CivilClock for Clock{fn local_date(&self,t:i64)->Result<CivilDate,ScheduleError>{CivilDate{year:1970,month:1,day:1}.add_days(t.div_euclid(86400000)).ok_or(ScheduleError::CivilTimeUnavailable)}fn map_local_minute(&self,d:CivilDate,m:u16)->Result<LocalMapping,ScheduleError>{let n=match(d.year,d.month){(1969,12)=>i64::from(d.day)-32,(1970,1)=>i64::from(d.day)-1,_=>return Err(ScheduleError::CivilTimeUnavailable)};Ok(LocalMapping::Single(n*86400000+i64::from(m)*60000))}}
fn now(m:i64)->i64{3*86400000+m*60000}
fn clear()->Constraints{Constraints{locked:Some(false),game_active:Some(false),standalone_running:Some(false)}}
fn pair(t:ThemeTarget)->Observation{Observation{apps:Some(t),system:Some(t)}}
fn running()->Coordinator{let mut c=Coordinator::default();c.adopt_config(AutoThemeConfig{enabled:true,..Default::default()}).unwrap();c.update_constraints(clear());c}
fn plan(c:&Coordinator,t:i64)->Schedule{evaluate(c.config(),t,Location::Unavailable,&Clock).unwrap().unwrap()}
fn reserve(c:&mut Coordinator,t:i64,o:Observation)->WritePermit{let p=plan(c,t);let token=c.begin_plan().unwrap();match c.consider(token,p,t,o){Action::Propose(x)=>x,x=>panic!("{x:?}")}}
#[test]fn config_cancel_pending(){let mut c=running();let p=reserve(&mut c,now(500),pair(ThemeTarget::Dark));c.adopt_config(Default::default()).unwrap();assert_eq!(c.authorize_write(p,now(500),pair(ThemeTarget::Dark)),Err(Block::Disabled));assert_eq!(c.abandon(p),WriteEnd::Abandoned);assert!(!c.is_in_flight());}
#[test]fn partial_attempt_and_next_boundary(){let mut c=running();let dark=pair(ThemeTarget::Dark);let p=reserve(&mut c,now(500),dark);assert_eq!(c.authorize_write(p,now(500),dark),Ok(ThemeTarget::Light));let mixed=Observation{apps:Some(ThemeTarget::Light),system:Some(ThemeTarget::Dark)};assert_eq!(c.finish(p,true,mixed),WriteEnd::FailedOrPartial);let token=c.begin_plan().unwrap();assert_eq!(c.consider(token,plan(&c,now(501)),now(501),mixed),Action::Keep(Block::AlreadyAttempted));let next=reserve(&mut c,now(1150),mixed);assert_eq!(next.target(),ThemeTarget::Dark);}
#[test]fn manual_and_own_broadcast(){let mut c=running();let t=now(500);let p=plan(&c,t);let token=c.begin_plan().unwrap();assert!(!c.observed_theme_change(token,p,t,true,true));assert!(c.observed_theme_change(token,p,t,true,false));let token=c.begin_plan().unwrap();assert_eq!(c.consider(token,p,t,pair(ThemeTarget::Dark)),Action::Keep(Block::ManualUntil(now(1140))));let next=reserve(&mut c,now(1140),pair(ThemeTarget::Light));assert_eq!(next.target(),ThemeTarget::Dark);}
#[test]fn fresh_before_apply(){let mut c=running();let p=reserve(&mut c,now(500),pair(ThemeTarget::Dark));assert_eq!(c.authorize_write(p,now(500),pair(ThemeTarget::Light)),Err(Block::ManualUntil(now(1140))));assert_eq!(c.abandon(p),WriteEnd::Abandoned);}
#[test]fn game_lock_unknown_and_stale(){let mut c=running();let p=reserve(&mut c,now(500),pair(ThemeTarget::Dark));c.update_constraints(Constraints{locked:Some(true),..clear()});assert_eq!(c.authorize_write(p,now(500),pair(ThemeTarget::Dark)),Err(Block::Locked));c.abandon(p);c.update_constraints(Constraints{game_active:Some(true),..clear()});let t=c.begin_plan().unwrap();assert_eq!(c.consider(t,plan(&c,now(500)),now(500),pair(ThemeTarget::Dark)),Action::Keep(Block::Gaming));c.update_constraints(Constraints{game_active:None,..clear()});assert_eq!(c.consider(t,plan(&c,now(500)),now(500),pair(ThemeTarget::Dark)),Action::Keep(Block::UnknownState));c.update_constraints(clear());let p=reserve(&mut c,now(500),pair(ThemeTarget::Dark));assert_eq!(c.authorize_write(p,now(1141),pair(ThemeTarget::Dark)),Err(Block::Stale));}
#[test]fn read_unknown_no_write(){let mut c=running();let t=c.begin_plan().unwrap();let p=plan(&c,now(500));assert_eq!(c.consider(t,p,now(500),Observation::default()),Action::Keep(Block::ReadUnavailable));assert_eq!(c.consider(t,p,now(500),pair(ThemeTarget::Light)),Action::Keep(Block::AlreadyTarget));}
}
