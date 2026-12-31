//! Foreground user permission, bounded one-time native fix. No coordinate storage/upload.
use super::{config::Permission,schedule::{GeoPosition,Location},location_policy::{self,Source},windows_clock::now_utc_ms};
use crate::app::auto_theme::AutoThemeConfig;
use std::{sync::mpsc::{self,Sender,Receiver},time::Duration};
use windows::{Devices::Geolocation::{Geolocator,GeolocationAccessStatus,Geoposition,PositionSource},Foundation::{AsyncOperationCompletedHandler,AsyncStatus,IAsyncOperation,TimeSpan},Win32::System::WinRT::{RoInitialize,RoUninitialize,RO_INIT_MULTITHREADED,RO_INIT_SINGLETHREADED}};
struct Apartment;impl Drop for Apartment{fn drop(&mut self){unsafe{RoUninitialize();}}}
#[derive(Clone, Copy)]
pub struct PermissionResult{pub(super) revision:u64,pub(super) config:AutoThemeConfig,pub(super) permission:Permission}
impl PermissionResult{pub fn permission(&self)->Permission{self.permission}}
/// Retain on actual UI thread until completion/cancel; callback marshals to UI and never persists.
pub struct PermissionRequest{op:IAsyncOperation<GeolocationAccessStatus>,_apartment:Apartment,_thread:std::marker::PhantomData<std::rc::Rc<()>>}
impl Drop for PermissionRequest{fn drop(&mut self){if self.op.Status().ok()==Some(AsyncStatus::Started){let _=self.op.Cancel();}}}
pub fn request_permission(revision:u64,draft:AutoThemeConfig,on_done:impl FnOnce(PermissionResult)+Send+'static)->Result<PermissionRequest,String>{
 if !draft.needs_location()||draft.validate().is_err()||!crate::native::win32::is_app_foreground(){return Err("Location permission requires an enabled sun strategy in the foreground".into())}
 unsafe{RoInitialize(RO_INIT_SINGLETHREADED)}.map_err(|_|"Foreground WinRT apartment unavailable".to_string())?;
 let apartment=Apartment;let op=Geolocator::RequestAccessAsync().map_err(|_|"Windows location permission unavailable".to_string())?;
 let mut cb=Some(on_done);
 op.SetCompleted(&AsyncOperationCompletedHandler::new(move|sender,status|{
 let permission=if status==AsyncStatus::Completed{match sender.as_ref().and_then(|s|s.GetResults().ok()){Some(GeolocationAccessStatus::Allowed)=>Permission::Allowed,Some(GeolocationAccessStatus::Denied)=>Permission::Denied,_=>Permission::Unavailable}}else{Permission::Unavailable};
 if let Some(cb)=cb.take(){cb(PermissionResult{revision,config:draft,permission})}Ok(())
 })).map_err(|_|"Windows location permission completion unavailable".to_string())?;
 Ok(PermissionRequest{op,_apartment:apartment,_thread:std::marker::PhantomData})
}
const EPOCH:i64=116_444_736_000_000_000;
fn position(p:Geoposition)->Option<GeoPosition>{
 let c=p.Coordinate().ok()?;let point=c.Point().ok()?.Position().ok()?;
 let ts=c.Timestamp().ok()?.UniversalTime.checked_sub(EPOCH)?/10000;
 let age=now_utc_ms().ok()?.checked_sub(ts)?;
 let source=if matches!(c.PositionSource().ok()?,PositionSource::Cellular|PositionSource::Satellite|PositionSource::WiFi|PositionSource::Obfuscated){Source::Authorized}else{Source::Untrusted};
 location_policy::valid_fix(point.Latitude,point.Longitude,c.Accuracy().ok()?,age,source)
}
enum Signal{Finished(Location),Cancel}
pub struct Cancellation(Sender<Signal>);impl Cancellation{pub fn cancel(self){let _=self.0.send(Signal::Cancel);}}
fn read_once(rx:Receiver<Signal>,tx:Sender<Signal>,fresh:bool)->Location{
 if matches!(rx.try_recv(),Ok(Signal::Cancel)){return Location::Unavailable}
 if unsafe{RoInitialize(RO_INIT_MULTITHREADED)}.is_err(){return Location::Unavailable}
 let _apt=Apartment;let Ok(locator)=Geolocator::new()else{return Location::Unavailable};
 if matches!(rx.try_recv(),Ok(Signal::Cancel)){return Location::Unavailable}
 // Explicit refresh must bypass Windows' normal ten-minute position cache.
 let max_age = if fresh { 0 } else { 10*60*10_000_000 };
 let op=match locator.GetGeopositionAsyncWithAgeAndTimeout(TimeSpan{Duration:max_age},TimeSpan{Duration:8*10_000_000}){Ok(o)=>o,Err(e)if e.code().0 as u32==0x80070005=>return Location::Denied,Err(_)=>return Location::Unavailable};
 let installed=op.SetCompleted(&AsyncOperationCompletedHandler::new(move|sender,status|{
 let result=if status==AsyncStatus::Completed{sender.as_ref().and_then(|s|s.GetResults().ok()).and_then(position).map(Location::Verified).unwrap_or(Location::Unavailable)}
 else if sender.as_ref().and_then(|s|s.ErrorCode().ok()).is_some_and(|e|e.0 as u32==0x80070005){Location::Denied}else{Location::Unavailable};
 let _=tx.send(Signal::Finished(result));Ok(())}));
 if installed.is_err(){let _=op.Cancel();return Location::Unavailable}
 let result=match rx.recv_timeout(Duration::from_secs(12)){Ok(Signal::Finished(l))=>l,_=>{let _=op.Cancel();Location::Unavailable}};
 let _=op.Close();result
}
pub fn request_fix(fresh:bool,on_done:impl FnOnce(Location)+Send+'static)->Result<Cancellation,String>{
 let(tx,rx)=mpsc::channel();let ct=tx.clone();std::thread::Builder::new().name("md-theme-location".into()).spawn(move||on_done(read_once(rx,ct,fresh))).map_err(|_|"Location worker unavailable".to_string())?;Ok(Cancellation(tx))
}
