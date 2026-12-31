use crate::app::auto_theme::{AutoThemeConfig,Strategy};
#[derive(Debug,Clone,Copy,PartialEq,Eq)]pub enum Permission{NotRequested,Allowed,Denied,Unavailable}
impl Permission{fn code(self)->&'static str{match self{Self::NotRequested=>"none",Self::Allowed=>"allowed",Self::Denied=>"denied",Self::Unavailable=>"unavailable"}}fn decode(s:&str)->Option<Self>{Some(match s{"none"=>Self::NotRequested,"allowed"=>Self::Allowed,"denied"=>Self::Denied,"unavailable"=>Self::Unavailable,_=>return None})}}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]pub struct Record{pub config:AutoThemeConfig,pub revision:u64,pub enable_epoch:u64,pub permission:Permission}
impl Default for Record{fn default()->Self{Self{config:Default::default(),revision:0,enable_epoch:0,permission:Permission::NotRequested}}}
pub(crate) fn is_config_key(name:&str)->bool{name.eq_ignore_ascii_case("AutoTheme.ConfigV2")}
pub(crate) fn is_status_key(name:&str)->bool{name.eq_ignore_ascii_case("AutoTheme.StatusV1")}
impl Record{
pub(crate) fn disabled_for_background(self)->Option<Self>{
    self.update_with_permission(AutoThemeConfig{enabled:false,..self.config},Permission::NotRequested)
}
/// Preserve schedule choices, never imported revision, epoch or consent.
/// Advance local revision even if imported choices match.
pub(crate) fn restore_schedule(self,imported:Self)->Option<Self>{
    Some(Self{config:AutoThemeConfig{enabled:false,..imported.config}.validate().ok()?,
        revision:self.revision.checked_add(1)?,enable_epoch:self.enable_epoch,
        permission:Permission::NotRequested})
}
/// Export schedule data only; import must still sanitize untrusted old backups.
pub(crate) fn backup_projection(self)->Self{
    Self{config:AutoThemeConfig{enabled:false,..self.config},revision:0,enable_epoch:0,permission:Permission::NotRequested}
}
pub fn encode(self)->String{format!("2:{}:{}:{}:{}:{}:{}:{}",self.revision,self.enable_epoch,u8::from(self.config.enabled),match self.config.strategy{Strategy::Fixed=>"fixed",Strategy::SunEvents=>"sun"},self.config.light_minute,self.config.dark_minute,self.permission.code())}
pub fn decode(s:&str)->Option<Self>{if s.len()>128{return None}let mut a=s.split(':');if a.next()? !="2"{return None}
let revision=a.next()?.parse().ok()?;let enable_epoch=a.next()?.parse().ok()?;let enabled=match a.next()?{"0"=>false,"1"=>true,_=>return None};
let strategy=match a.next()?{"fixed"=>Strategy::Fixed,"sun"=>Strategy::SunEvents,_=>return None};
let config=AutoThemeConfig{enabled,strategy,light_minute:a.next()?.parse().ok()?,dark_minute:a.next()?.parse().ok()?}.validate().ok()?;
let permission=Permission::decode(a.next()?)?;
if a.next().is_some()||enable_epoch>revision||(enabled&&enable_epoch==0)||(!config.needs_location()&&permission!=Permission::NotRequested){return None}
Some(Self{config,revision,enable_epoch,permission})}
pub fn update(self,c:AutoThemeConfig)->Option<Self>{self.update_with_permission(c,if c.needs_location(){self.permission}else{Permission::NotRequested})}
pub fn update_with_permission(self,c:AutoThemeConfig,p:Permission)->Option<Self>{let c=c.validate().ok()?;if !c.needs_location()&&p!=Permission::NotRequested{return None}
if c==self.config&&p==self.permission{return Some(self)}
Some(Self{config:c,revision:self.revision.checked_add(1)?,enable_epoch:if c.enabled&&!self.config.enabled{self.enable_epoch.checked_add(1)?}else{self.enable_epoch},permission:p})}}
#[cfg(test)]mod tests{use super::*;#[test]fn defaults_and_revision(){let r=Record::default();assert_eq!(Record::decode(&r.encode()),Some(r));let c=AutoThemeConfig{enabled:true,strategy:Strategy::SunEvents,..r.config};let n=r.update_with_permission(c,Permission::Allowed).unwrap();assert_eq!(Record::decode(&n.encode()),Some(n));let off=n.update(r.config).unwrap();assert_eq!(off.permission,Permission::NotRequested);assert_eq!(off.update(c).unwrap().enable_epoch,2);assert!(Record::decode("2:1:1:1:fixed:420:1140:allowed").is_none());}}

#[cfg(test)]mod background_restore_tests{
 use super::*;
 #[test]fn disable_preserves_schedule_and_invalidates_consent(){
  let initial=Record::default();
  let enabled=initial.update_with_permission(AutoThemeConfig{enabled:true,strategy:Strategy::SunEvents,light_minute:345,dark_minute:1300},Permission::Allowed).unwrap();
  let off=enabled.disabled_for_background().unwrap();
  assert!(!off.config.enabled);assert_eq!(off.permission,Permission::NotRequested);
  assert_eq!(off.config.light_minute,345);assert_eq!(off.config.dark_minute,1300);assert_eq!(off.config.strategy,Strategy::SunEvents);
  assert_eq!(off.revision,enabled.revision+1);assert_eq!(off.enable_epoch,enabled.enable_epoch);
  assert_eq!(off.disabled_for_background(),Some(off));assert_eq!(Record::default().disabled_for_background(),Some(Record::default()));
 }
 #[test]fn rollback_disable_roundtrip_never_resumes_old_consent_on_upgrade(){
  use crate::app::auto_theme::{AutoThemeModel,plan};
  let initial=Record::default();
  let enabled=initial.update_with_permission(AutoThemeConfig{enabled:true,strategy:Strategy::SunEvents,light_minute:450,dark_minute:1200},Permission::Allowed).unwrap();
  // The upgrade can have an outstanding generation: it is invalidated by persisted off.
  let mut model=AutoThemeModel::default();model.adopt_config(enabled.config).unwrap();
  let pending=model.begin_plan().unwrap();
  // Legacy/no-scheduler logic uses the exact same persisted projection.
  let old=Record::decode(&enabled.encode()).unwrap();
  let disabled=old.disabled_for_background().unwrap();
  let after_upgrade=Record::decode(&disabled.encode()).unwrap();
  assert_eq!(after_upgrade.permission,Permission::NotRequested);
  assert_eq!(after_upgrade.config,AutoThemeConfig{enabled:false,..enabled.config});
  assert_eq!(after_upgrade.revision,enabled.revision+1);
  assert_eq!(after_upgrade.enable_epoch,enabled.enable_epoch);
  model.adopt_config(after_upgrade.config).unwrap();
  assert!(!model.accepts(pending));assert!(model.begin_plan().is_none());
  assert_eq!(plan(after_upgrade.config,600,None).unwrap(),None);
  let reenabled=after_upgrade.update(enabled.config).unwrap();
  assert_eq!(reenabled.permission,Permission::NotRequested);
  assert_eq!(reenabled.enable_epoch,enabled.enable_epoch+1);
 }
 #[test]fn restore_ignores_exported_generation_and_consent(){
  let initial=Record::default();
  let current=initial.update(AutoThemeConfig{enabled:true,..initial.config}).unwrap();
  let imported=Record{config:AutoThemeConfig{enabled:true,strategy:Strategy::SunEvents,light_minute:500,dark_minute:1000},revision:99,enable_epoch:40,permission:Permission::Allowed};
  let next=current.restore_schedule(imported).unwrap();
  assert_eq!((next.revision,next.enable_epoch),(current.revision+1,current.enable_epoch));
  assert_eq!(next.permission,Permission::NotRequested);assert!(!next.config.enabled);
  assert_eq!((next.config.strategy,next.config.light_minute,next.config.dark_minute),(Strategy::SunEvents,500,1000));
  assert_eq!(next.restore_schedule(imported).unwrap().revision,next.revision+1);
  let exhausted=Record{revision:u64::MAX,..current};assert!(exhausted.restore_schedule(imported).is_none());
  let export=imported.backup_projection();assert!(!export.config.enabled);assert_eq!(export.permission,Permission::NotRequested);assert_eq!(Record::decode(&export.encode()),Some(export));
  assert!(is_config_key("autotheme.configv2"));assert!(is_status_key("AUTOTHEME.STATUSV1"));
 }
}
