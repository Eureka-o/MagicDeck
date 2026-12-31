use super::schedule::GeoPosition;
pub const MAX_AGE_MS:i64=15*60*1000;pub const MAX_FUTURE_SKEW_MS:i64=5*60*1000;pub const MIN_REFRESH_SECS:u64=30*60;pub const MAX_CACHE_SECS:u64=12*60*60;
#[derive(Debug,Clone,Copy,PartialEq,Eq)]pub enum Source{Authorized,Untrusted}
pub fn valid_fix(lat:f64,lon:f64,accuracy:f64,age:i64,source:Source)->Option<GeoPosition>{
(source==Source::Authorized&&lat.is_finite()&&lon.is_finite()&&accuracy.is_finite()&&(-90.0..=90.0).contains(&lat)&&(-180.0..=180.0).contains(&lon)&&(0.0..=100_000.0).contains(&accuracy)&&(-MAX_FUTURE_SKEW_MS..=MAX_AGE_MS).contains(&age)).then_some(GeoPosition{latitude:lat,longitude:lon})}
pub fn accepts_completion(active:Option<u64>,rev:u64,id:u64,result_rev:u64)->bool{active==Some(id)&&rev==result_rev}
pub fn refresh_due(can:bool,event:bool,age:Option<u64>)->bool{can&&(age.is_none()||event)&&age.map_or(true,|a|a>=MIN_REFRESH_SECS)}
pub fn cache_fresh(age:Option<u64>)->bool{age.is_some_and(|a|a<=MAX_CACHE_SECS)}
#[cfg(test)]mod tests{use super::*;#[test]fn rejects_fake_stale(){assert!(valid_fix(30.0,114.0,100.0,1,Source::Authorized).is_some());assert!(valid_fix(30.0,114.0,100.0,-1,Source::Authorized).is_some());assert!(valid_fix(30.0,114.0,100.0,-MAX_FUTURE_SKEW_MS,Source::Authorized).is_some());assert!(valid_fix(30.0,114.0,100.0,-MAX_FUTURE_SKEW_MS-1,Source::Authorized).is_none());assert!(valid_fix(30.0,114.0,100.0,MAX_AGE_MS+1,Source::Authorized).is_none());assert!(valid_fix(30.0,114.0,100.0,1,Source::Untrusted).is_none());assert!(!accepts_completion(None,3,1,1));assert!(!accepts_completion(Some(2),3,2,1));assert!(accepts_completion(Some(2),3,2,3));assert!(!refresh_due(true,false,Some(MIN_REFRESH_SECS)));assert!(refresh_due(true,true,Some(MIN_REFRESH_SECS)));assert!(!cache_fresh(Some(MAX_CACHE_SECS+1)));}}
