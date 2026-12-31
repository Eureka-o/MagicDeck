//! SolarSwitch v1.0.1 Personalize provider, MIT 0485897df21e01a13334a5274c844890be425dee; copyright 2026 Eureka-o. See SOLARSWITCH-LICENSE.txt.
use super::coordinator::Observation;use crate::app::auto_theme::ThemeTarget;
pub trait Personalize{fn read(&self)->Observation;fn write_apps(&mut self,t:ThemeTarget)->bool;fn write_system(&mut self,t:ThemeTarget)->bool;}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]pub struct ApplyResult{pub actual:Observation,pub success:bool,pub changed:bool}
pub fn apply(p:&mut impl Personalize,expected:Observation,target:ThemeTarget)->ApplyResult{
 let before=p.read();let mut success=before==expected&&before.apps.is_some()&&before.system.is_some();
 if success&&before.apps!=Some(target){success=p.write_apps(target)}
 if success&&before.system!=Some(target){let mid=p.read();success=mid.apps==Some(target)&&mid.system==before.system;if success{success=p.write_system(target)}}
 let actual=p.read();ApplyResult{actual,success:success&&actual.apps==Some(target)&&actual.system==Some(target),changed:actual!=before}
}
#[cfg(windows)]pub mod native{
use super::*;use windows_sys::Win32::{Foundation::ERROR_SUCCESS,System::Registry::*,UI::WindowsAndMessaging::*};use std::ptr::{null,null_mut};
const PATH:&str=r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";const APPS:&str="AppsUseLightTheme";const SYSTEM:&str="SystemUsesLightTheme";
fn wide(s:&str)->Vec<u16>{s.encode_utf16().chain(Some(0)).collect()}
struct Key(HKEY);impl Key{fn open(a:REG_SAM_FLAGS)->Option<Self>{let mut k=null_mut();(unsafe{RegOpenKeyExW(HKEY_CURRENT_USER,wide(PATH).as_ptr(),0,a,&mut k)}==ERROR_SUCCESS).then_some(Self(k))}
fn get(&self,n:&str)->Option<ThemeTarget>{let mut ty=0;let mut size=4;let mut d=2u32;let r=unsafe{RegQueryValueExW(self.0,wide(n).as_ptr(),null(),&mut ty,(&mut d as *mut u32).cast(),&mut size)};if r!=ERROR_SUCCESS||ty!=REG_DWORD||size!=4{return None}match d{0=>Some(ThemeTarget::Dark),1=>Some(ThemeTarget::Light),_=>None}}
fn put(&self,n:&str,t:ThemeTarget)->bool{let d=u32::from(t==ThemeTarget::Light).to_le_bytes();unsafe{RegSetValueExW(self.0,wide(n).as_ptr(),0,REG_DWORD,d.as_ptr(),4)==ERROR_SUCCESS}}}
impl Drop for Key{fn drop(&mut self){unsafe{RegCloseKey(self.0);}}}
pub struct WindowsTheme;impl Personalize for WindowsTheme{
fn read(&self)->Observation{let Some(k)=Key::open(KEY_QUERY_VALUE)else{return Observation::default()};Observation{apps:k.get(APPS),system:k.get(SYSTEM)}}
fn write_apps(&mut self,t:ThemeTarget)->bool{Key::open(KEY_SET_VALUE).is_some_and(|k|k.put(APPS,t))}
fn write_system(&mut self,t:ThemeTarget)->bool{Key::open(KEY_SET_VALUE).is_some_and(|k|k.put(SYSTEM,t))}}
pub fn broadcast()->bool{static SECTION:&[u16]=&[73,109,109,101,114,115,105,118,101,67,111,108,111,114,83,101,116,0];let mut out=0;unsafe{SendMessageTimeoutW(HWND_BROADCAST,WM_SETTINGCHANGE,0,SECTION.as_ptr() as isize,SMTO_ABORTIFHUNG|SMTO_BLOCK,250,&mut out)!=0}}
}
#[cfg(test)]mod tests{use super::*;struct Mock{a:Observation,n:u32,fail:bool}impl Personalize for Mock{fn read(&self)->Observation{self.a}fn write_apps(&mut self,t:ThemeTarget)->bool{self.n+=1;self.a.apps=Some(t);true}fn write_system(&mut self,t:ThemeTarget)->bool{self.n+=1;if self.fail{return false}self.a.system=Some(t);true}}
#[test]fn no_repeat_or_rollback(){let d=Some(ThemeTarget::Dark);let l=Some(ThemeTarget::Light);let a=Observation{apps:d,system:d};let mut m=Mock{a,n:0,fail:true};let r=apply(&mut m,a,ThemeTarget::Light);assert!(!r.success);assert_eq!(r.actual,Observation{apps:l,system:d});assert_eq!(m.n,2);assert!(!apply(&mut m,a,ThemeTarget::Light).success);assert_eq!(m.n,2);}}
