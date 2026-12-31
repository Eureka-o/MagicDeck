//! Recovery of P5 civil/astronomical schedule. Rebuilt after cloud workspace loss.
//! Solar formula adapted from Eureka-o/SolarSwitch v1.0.1, MIT,
//! 0485897df21e01a13334a5274c844890be425dee src/solar.rs and time_util.rs.
//! Copyright (c) 2026 Eureka-o. See SOLARSWITCH-LICENSE.txt.
use crate::app::auto_theme::{AutoThemeConfig,PlanReason,Strategy,ThemeTarget};
const MIN:i64=60_000; const DAY:i64=86_400_000;
#[derive(Debug,Clone,Copy,PartialEq,Eq,PartialOrd,Ord)]
pub struct CivilDate{pub year:i32,pub month:u32,pub day:u32}
fn days(y:i32,m:u32,d:u32)->i64{
 let y=i64::from(y)-i64::from(m<=2);let m=i64::from(m);
 let era=y.div_euclid(400);let yoe=y-era*400;
 let doy=(153*(if m>2{m-3}else{m+9})+2)/5+i64::from(d)-1;
 era*146097+yoe*365+yoe/4-yoe/100+doy-719468
}
fn civil(z:i64)->CivilDate{
 let z=z+719468;let era=z.div_euclid(146097);let doe=z-era*146097;
 let yoe=(doe-doe/1460+doe/36524-doe/146096)/365;let y=yoe+era*400;
 let doy=doe-(365*yoe+yoe/4-yoe/100);let mp=(5*doy+2)/153;
 let day=doy-(153*mp+2)/5+1;let month=if mp<10{mp+3}else{mp-9};
 CivilDate{year:(y+i64::from(month<=2))as i32,month:month as u32,day:day as u32}
}
impl CivilDate{
 fn civil_days(self)->Option<i64>{
  if !(1..=9999).contains(&self.year)||!(1..=12).contains(&self.month)||!(1..=31).contains(&self.day){return None}
  let n=days(self.year,self.month,self.day);(civil(n)==self).then_some(n)
 }
 pub fn add_days(self,n:i64)->Option<Self>{let n=self.civil_days()?.checked_add(n)?;(days(1,1,1)..=days(9999,12,31)).contains(&n).then(||civil(n))}
}
#[derive(Debug,Clone,Copy,PartialEq,Eq)] pub enum ScheduleError{InvalidConfig,CivilTimeUnavailable,NoBoundary}
#[derive(Debug,Clone,Copy,PartialEq,Eq)] pub enum LocalMapping{
 Single(i64), Fold{earlier_utc_ms:i64,later_utc_ms:i64},Gap{first_valid_utc_ms:i64}
}
impl LocalMapping{fn boundary(self)->Result<i64,ScheduleError>{match self{
 Self::Single(t)|Self::Gap{first_valid_utc_ms:t}=>Ok(t),
 Self::Fold{earlier_utc_ms,later_utc_ms}if earlier_utc_ms<later_utc_ms=>Ok(earlier_utc_ms),
 _=>Err(ScheduleError::CivilTimeUnavailable)
}}}
pub trait CivilClock{fn local_date(&self,utc:i64)->Result<CivilDate,ScheduleError>;fn map_local_minute(&self,d:CivilDate,m:u16)->Result<LocalMapping,ScheduleError>;}
#[derive(Clone,Copy,PartialEq)]pub struct GeoPosition{pub latitude:f64,pub longitude:f64}
impl GeoPosition{fn valid(self)->bool{self.latitude.is_finite()&&self.longitude.is_finite()&&(-90.0..=90.0).contains(&self.latitude)&&(-180.0..=180.0).contains(&self.longitude)}}
#[derive(Clone,Copy,PartialEq)]pub enum Location{Unavailable,Denied,Verified(GeoPosition)}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]pub enum FallbackReason{LocationUnavailable,LocationDenied,InvalidPosition,SunEventsUnavailable}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]pub struct Boundary{pub civil_date:CivilDate,pub target:ThemeTarget,pub utc_ms:i64,local_minute:u16}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]pub struct Schedule{pub current:Boundary,pub next:Boundary,pub reason:PlanReason,pub fallback:Option<FallbackReason>}
fn select(now:i64,mut all:Vec<Boundary>,reason:PlanReason,fallback:Option<FallbackReason>)->Result<Schedule,ScheduleError>{
 all.sort_unstable_by_key(|e|(e.utc_ms,e.civil_date,e.local_minute));
 let current=all.iter().rev().find(|e|e.utc_ms<=now).copied().ok_or(ScheduleError::NoBoundary)?;
 let t=all.iter().find(|e|e.utc_ms>now).ok_or(ScheduleError::NoBoundary)?.utc_ms;
 let next=all.iter().rev().find(|e|e.utc_ms==t).copied().ok_or(ScheduleError::NoBoundary)?;
 Ok(Schedule{current,next,reason,fallback})
}
fn event(date:CivilDate,p:GeoPosition,rise:bool)->Option<i64>{
 let start=date.civil_days()?.checked_mul(DAY)?;
 let jc=(start as f64/DAY as f64+2440587.5-p.longitude/360.0-2451545.0)/36525.0;
 let l=(280.46646+jc*(36000.76983+jc*0.0003032)).rem_euclid(360.0);
 let m=(357.52911+jc*(35999.05029-0.0001537*jc)).to_radians();
 let e=0.016708634-jc*(0.000042037+0.0000001267*jc);
 let ctr=m.sin()*(1.914602-jc*(0.004817+0.000014*jc))+(2.0*m).sin()*(0.019993-0.000101*jc)+(3.0*m).sin()*0.000289;
 let omega=(125.04-1934.136*jc).to_radians();
 let app=(l+ctr-0.00569-0.00478*omega.sin()).to_radians();
 let obliq=23.0+(26.0+(21.448-jc*(46.815+jc*(0.00059-jc*0.001813)))/60.0)/60.0+0.00256*omega.cos();
 let decl=(obliq.to_radians().sin()*app.sin()).asin();let y=(obliq/2.0).to_radians().tan().powi(2);let l=l.to_radians();
 let eq=4.0*(y*(2.0*l).sin()-2.0*e*m.sin()+4.0*e*y*m.sin()*(2.0*l).cos()-0.5*y*y*(4.0*l).sin()-1.25*e*e*(2.0*m).sin()).to_degrees();
 let lat=p.latitude.to_radians();let ha=90.833_f64.to_radians().cos()/(lat.cos()*decl.cos())-lat.tan()*decl.tan();
 if !(-1.0..=1.0).contains(&ha){return None}
 let ha=ha.acos().to_degrees();let min=720.0-4.0*(p.longitude+if rise{ha}else{-ha})-eq;
 let ms=(min*MIN as f64).round();if !ms.is_finite()||ms.abs()>2.0*DAY as f64{return None}start.checked_add(ms as i64)
}
fn solar_day(d:CivilDate,p:GeoPosition,c:&impl CivilClock)->Result<Option<[Boundary;2]>,ScheduleError>{
 let mut r=None;let mut s=None;
 for shift in -2..=2{let seed=d.add_days(shift).ok_or(ScheduleError::CivilTimeUnavailable)?;
  for (rise,t,slot) in [(true,ThemeTarget::Light,&mut r),(false,ThemeTarget::Dark,&mut s)]{
   if let Some(utc_ms)=event(seed,p,rise){if c.local_date(utc_ms)?==d{
    if slot.is_some(){return Ok(None)}*slot=Some(Boundary{civil_date:d,target:t,utc_ms,local_minute:0});
   }}
  }
 }
 Ok(match(r,s){(Some(r),Some(s))if r.utc_ms!=s.utc_ms=>Some([r,s]),_=>None})
}
fn solar(now:i64,d:CivilDate,p:GeoPosition,c:&impl CivilClock)->Result<Option<Schedule>,ScheduleError>{
 let Some(today)=solar_day(d,p,c)? else{return Ok(None)};let mut all=today.to_vec();
 for delta in [-1,1]{
  if (delta==-1&&today.iter().all(|b|b.utc_ms>now))||(delta==1&&today.iter().all(|b|b.utc_ms<=now)){
   let Some(adj)=solar_day(d.add_days(delta).ok_or(ScheduleError::CivilTimeUnavailable)?,p,c)?else{return Ok(None)};all.extend(adj);
  }
 }
 Ok(Some(select(now,all,PlanReason::VerifiedSunEvents,None)?))
}
pub fn evaluate(config:AutoThemeConfig,now:i64,loc:Location,c:&impl CivilClock)->Result<Option<Schedule>,ScheduleError>{
 let config=config.validate().map_err(|_|ScheduleError::InvalidConfig)?; if !config.enabled{return Ok(None)}
 let d=c.local_date(now)?;d.civil_days().ok_or(ScheduleError::CivilTimeUnavailable)?;
 let fallback=if config.strategy==Strategy::Fixed{None}else{Some(match loc{
 Location::Unavailable=>FallbackReason::LocationUnavailable,Location::Denied=>FallbackReason::LocationDenied,
 Location::Verified(p)if !p.valid()=>FallbackReason::InvalidPosition,
 Location::Verified(p)=>{if let Some(plan)=solar(now,d,p,c)?{return Ok(Some(plan))}FallbackReason::SunEventsUnavailable}
 })};
 let mut all=Vec::with_capacity(10);
 for shift in -2..=2{let day=d.add_days(shift).ok_or(ScheduleError::CivilTimeUnavailable)?;
  for (m,target)in [(config.light_minute,ThemeTarget::Light),(config.dark_minute,ThemeTarget::Dark)]{
    all.push(Boundary{civil_date:day,target,utc_ms:c.map_local_minute(day,m)?.boundary()?,local_minute:m});
 }}
 Ok(Some(select(now,all,if fallback.is_some(){PlanReason::FixedFallback}else{PlanReason::FixedSchedule},fallback)?))
}
#[cfg(test)]mod tests{use super::*;
 struct Clock(i64);impl CivilClock for Clock{
 fn local_date(&self,t:i64)->Result<CivilDate,ScheduleError>{Ok(civil((t+self.0*MIN).div_euclid(DAY)))}
 fn map_local_minute(&self,d:CivilDate,m:u16)->Result<LocalMapping,ScheduleError>{Ok(LocalMapping::Single(d.civil_days().unwrap()*DAY+(i64::from(m)-self.0)*MIN))}}
 fn cfg()->AutoThemeConfig{AutoThemeConfig{enabled:true,..Default::default()}}
 #[test]fn fixed_cross_day(){let c=Clock(480);let t=days(2026,12,23)*DAY-480*MIN;let v=cfg();
 for(m,target)in[(0,ThemeTarget::Dark),(419,ThemeTarget::Dark),(420,ThemeTarget::Light),(1140,ThemeTarget::Dark)]{
 let p=evaluate(v,t+m*MIN,Location::Unavailable,&c).unwrap().unwrap();assert_eq!(p.current.target,target);assert!(p.next.utc_ms>t+m*MIN);}
 let v=AutoThemeConfig{light_minute:1200,dark_minute:300,..v};assert_eq!(evaluate(v,t,Location::Denied,&c).unwrap().unwrap().current.target,ThemeTarget::Light);}
 #[test]fn fallback_and_solar(){let c=Clock(480);let v=AutoThemeConfig{strategy:Strategy::SunEvents,..cfg()};let now=days(2026,6,21)*DAY;
 assert_eq!(evaluate(v,now,Location::Denied,&c).unwrap().unwrap().fallback,Some(FallbackReason::LocationDenied));
 let p=evaluate(v,now,Location::Verified(GeoPosition{latitude:30.0,longitude:114.0}),&c).unwrap().unwrap();assert_eq!(p.reason,PlanReason::VerifiedSunEvents);
 assert_eq!(evaluate(v,now,Location::Verified(GeoPosition{latitude:90.0,longitude:0.0}),&c).unwrap().unwrap().fallback,Some(FallbackReason::SunEventsUnavailable));}
 #[test]fn invalid_and_disabled(){let c=Clock(0);assert_eq!(evaluate(Default::default(),0,Location::Denied,&c),Ok(None));assert_eq!(evaluate(AutoThemeConfig{dark_minute:420,..cfg()},0,Location::Denied,&c),Err(ScheduleError::InvalidConfig));}
}

#[cfg(test)]mod recovery_acceptance{
use super::*;struct C;impl CivilClock for C{fn local_date(&self,t:i64)->Result<CivilDate,ScheduleError>{Ok(civil(t.div_euclid(DAY)))}fn map_local_minute(&self,d:CivilDate,m:u16)->Result<LocalMapping,ScheduleError>{let w=d.civil_days().ok_or(ScheduleError::CivilTimeUnavailable)?*DAY+i64::from(m)*MIN;if d.day==8&&(120..180).contains(&m){Ok(LocalMapping::Gap{first_valid_utc_ms:d.civil_days().unwrap()*DAY+180*MIN})}else if d.day==9&&(60..120).contains(&m){Ok(LocalMapping::Fold{earlier_utc_ms:w,later_utc_ms:w+60*MIN})}else{Ok(LocalMapping::Single(w))}}}
#[test]fn gap_and_fold(){let cfg=AutoThemeConfig{enabled:true,light_minute:130,dark_minute:140,..Default::default()};let d=days(2026,3,8)*DAY;let p=evaluate(cfg,d+179*MIN,Location::Unavailable,&C).unwrap().unwrap();assert_eq!(p.next.utc_ms,d+180*MIN);assert_eq!(p.next.target,ThemeTarget::Dark);let p=evaluate(cfg,d+180*MIN,Location::Unavailable,&C).unwrap().unwrap();assert_eq!(p.current.target,ThemeTarget::Dark);assert!(p.next.utc_ms>d+180*MIN);let d=days(2026,3,9)*DAY;let cfg=AutoThemeConfig{light_minute:90,dark_minute:500,..cfg};let p=evaluate(cfg,d+89*MIN,Location::Unavailable,&C).unwrap().unwrap();assert_eq!(p.next.utc_ms,d+90*MIN);let p=evaluate(cfg,d+150*MIN,Location::Unavailable,&C).unwrap().unwrap();assert_eq!(p.current.target,ThemeTarget::Light);assert_eq!(p.next.utc_ms,d+500*MIN);}
#[test]fn civil_arithmetic(){assert_eq!(CivilDate{year:2024,month:2,day:28}.add_days(1),Some(CivilDate{year:2024,month:2,day:29}));assert!(CivilDate{year:2026,month:2,day:29}.civil_days().is_none());assert!(CivilDate{year:1,month:1,day:1}.add_days(i64::MIN).is_none());}
#[test]fn genuine_season_difference(){let p=GeoPosition{latitude:30.0,longitude:114.0};let june=CivilDate{year:2026,month:6,day:21};let dec=CivilDate{year:2026,month:12,day:21};let light=|d|event(d,p,true).unwrap();let dark=|d|event(d,p,false).unwrap();assert!(dark(june)-light(june)>dark(dec)-light(dec));}
}
