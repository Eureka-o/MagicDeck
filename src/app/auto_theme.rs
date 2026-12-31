//! SOL-01/02 P2 neutral model only. No registry writes, geolocation, timers, or
//! actual Windows theme control. P5 tray executor owns scheduling and persistence.
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum Strategy{Fixed,SunEvents}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum ThemeTarget{Light,Dark}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub struct AutoThemeConfig{pub enabled:bool,pub strategy:Strategy,pub light_minute:u16,pub dark_minute:u16}
impl Default for AutoThemeConfig{fn default()->Self{Self{enabled:false,strategy:Strategy::Fixed,light_minute:420,dark_minute:1140}}}
impl AutoThemeConfig{
    pub fn validate(self)->Result<Self,&'static str>{
        if self.light_minute>=1440||self.dark_minute>=1440{return Err("Theme switching time must be within one local day");}
        if self.light_minute==self.dark_minute{return Err("Light and dark start times must differ");}
        Ok(self)
    }
    pub fn needs_location(self)->bool{self.enabled&&self.strategy==Strategy::SunEvents}
}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum PlanReason{FixedSchedule,VerifiedSunEvents,FixedFallback}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub struct ThemePlan{pub current:ThemeTarget,pub next:ThemeTarget,pub minutes_until_boundary:u16,pub reason:PlanReason}
/// Only genuine computed solar events count. No default/fabricated event pair
/// should enter this type: caller verifies location/date/timezone in P5.
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub struct SunEvents{pub sunrise_minute:u16,pub sunset_minute:u16,pub verified:bool}
fn daily_plan(now:u16,light:u16,dark:u16,reason:PlanReason)->ThemePlan{
    // Time since most recent occurrence, modulo local day: works across
    // midnight and at exact boundary. Next distance excludes current boundary.
    let since_light=(now+1440-light)%1440;
    let since_dark=(now+1440-dark)%1440;
    if since_light<since_dark{
        ThemePlan{current:ThemeTarget::Light,next:ThemeTarget::Dark,minutes_until_boundary:(dark+1440-now)%1440,reason}
    }else{
        ThemePlan{current:ThemeTarget::Dark,next:ThemeTarget::Light,minutes_until_boundary:(light+1440-now)%1440,reason}
    }
}
/// Pure planning helper for minute-of-day input. P5 must convert next local
/// boundary to the actual timezone/DST-aware instant, not just sleep for N*60.
pub fn plan(config:AutoThemeConfig,local_minute:u16,solar:Option<SunEvents>)->Result<Option<ThemePlan>,&'static str>{
    let c=config.validate()?;
    if !c.enabled{return Ok(None);}
    if local_minute>=1440{return Err("Current local time out of range");}
    let (light,dark,reason)=match c.strategy{
        Strategy::Fixed=>(c.light_minute,c.dark_minute,PlanReason::FixedSchedule),
        Strategy::SunEvents=>match solar{
            Some(s) if s.verified&&s.sunrise_minute<1440&&s.sunset_minute<1440&&s.sunrise_minute!=s.sunset_minute=>
                 (s.sunrise_minute,s.sunset_minute,PlanReason::VerifiedSunEvents),
            _=>(c.light_minute,c.dark_minute,PlanReason::FixedFallback),
        }
    };
    Ok(Some(daily_plan(local_minute,light,dark,reason)))
}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub struct ScheduleToken{generation:u64,sequence:u64}
/// Generation check is separate from UI. P5 executor must recheck immediately
/// before any theme write; accepting an old timer/location response is forbidden.
#[derive(Debug)]
pub struct AutoThemeModel{config:AutoThemeConfig,generation:u64,sequence:u64}
impl Default for AutoThemeModel{fn default()->Self{Self{config:AutoThemeConfig::default(),generation:0,sequence:0}}}
impl AutoThemeModel{
    pub fn config(&self)->AutoThemeConfig{self.config}
    /// Call only after full config validates/persists and tray reloads.
    /// Invalid edits leave prior effective config and generation unchanged.
    pub fn adopt_config(&mut self,new:AutoThemeConfig)->Result<bool,&'static str>{
        let new=new.validate()?;
        if new==self.config{return Ok(false);}
        self.config=new;
        self.generation=self.generation.checked_add(1).expect("theme config generation exhausted");
        self.sequence=0;Ok(true)
    }
    pub fn begin_plan(&mut self)->Option<ScheduleToken>{
        if !self.config.enabled{return None;}
        self.sequence=self.sequence.checked_add(1).expect("theme schedule sequence exhausted");
        Some(ScheduleToken{generation:self.generation,sequence:self.sequence})
    }
    pub fn accepts(&self,token:ScheduleToken)->bool{
        self.config.enabled&&token.generation==self.generation&&token.sequence==self.sequence
    }
}
#[cfg(test)]mod tests{
    use super::*;
    #[test]fn defaults_disabled_and_invalid_preserve_prior(){
        let mut m=AutoThemeModel::default();assert!(!m.config().enabled);assert_eq!(m.config().light_minute,420);
        assert_eq!(plan(m.config(),420,None).unwrap(),None);assert!(m.begin_plan().is_none());
        let mut c=m.config();c.enabled=true;c.dark_minute=420;assert!(m.adopt_config(c).is_err());assert!(!m.config().enabled);
    }
    #[test]fn boundary_midnight_and_cross_midnight(){
        let mut c=AutoThemeConfig::default();c.enabled=true;
        for (minute,target) in [(0,ThemeTarget::Dark),(419,ThemeTarget::Dark),(420,ThemeTarget::Light),(1139,ThemeTarget::Light),(1140,ThemeTarget::Dark),(1439,ThemeTarget::Dark)]{
            let p=plan(c,minute,None).unwrap().unwrap();assert_eq!(p.current,target);assert!(p.minutes_until_boundary>0);
        }
        c.light_minute=1200;c.dark_minute=300;
        assert_eq!(plan(c,0,None).unwrap().unwrap().current,ThemeTarget::Light);
        assert_eq!(plan(c,300,None).unwrap().unwrap().current,ThemeTarget::Dark);
        assert_eq!(plan(c,1200,None).unwrap().unwrap().minutes_until_boundary,540);
    }
    #[test]fn solar_fallback_late_generation_and_disable(){
        let mut m=AutoThemeModel::default();let mut c=m.config();c.enabled=true;c.strategy=Strategy::SunEvents;m.adopt_config(c).unwrap();assert!(m.config().needs_location());
        let old=m.begin_plan().unwrap();let new=m.begin_plan().unwrap();assert!(!m.accepts(old));assert!(m.accepts(new));
        let fake=SunEvents{sunrise_minute:420,sunset_minute:1140,verified:false};assert_eq!(plan(c,500,Some(fake)).unwrap().unwrap().reason,PlanReason::FixedFallback);
        let real=SunEvents{verified:true,..fake};assert_eq!(plan(c,500,Some(real)).unwrap().unwrap().reason,PlanReason::VerifiedSunEvents);
        c.enabled=false;m.adopt_config(c).unwrap();assert!(!m.accepts(new));assert!(!m.config().needs_location());
    }
}
