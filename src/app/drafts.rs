//! Unsaved UI drafts unaffected by route changes and external snapshots.
//! Success is acknowledged by readback of the submitted value, not by setting
//! applied equal to the optimistic request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Draft<T>{applied:Option<T>,dirty:Option<T>,revision:u64,pending:Option<(u64,T)>}
impl<T> Default for Draft<T>{fn default()->Self{Self{applied:None,dirty:None,revision:0,pending:None}}}
impl<T:Clone+Eq> Draft<T>{
    pub fn applied(&self)->Option<&T>{self.applied.as_ref()}
    pub fn value(&self)->Option<&T>{self.dirty.as_ref().or(self.applied.as_ref())}
    pub fn is_dirty(&self)->bool{self.dirty.is_some()}
    pub fn revision(&self)->u64{self.revision}
    pub fn awaiting_readback(&self)->bool{self.pending.is_some()}
    pub fn edit(&mut self,value:T){
        if self.value()==Some(&value){return;}
        self.revision=self.revision.checked_add(1).expect("draft revision exhausted");
        self.dirty=if self.applied.as_ref()==Some(&value){None}else{Some(value)};
    }
    pub fn discard(&mut self){self.revision=self.revision.checked_add(1).expect("draft revision exhausted");self.dirty=None;self.pending=None;}
    pub fn mark_submitted(&mut self,revision:u64,value:T){self.pending=Some((revision,value));}
    /// Preserve newer or differing edits. Return true iff a write awaiting
    /// readback matched exactly; mismatched readback never claims success.
    pub fn observe_applied(&mut self,value:T)->bool{
        let matched=self.pending.as_ref().is_some_and(|(_,expected)|expected==&value);
        if matched{
            let (revision,_)=self.pending.take().unwrap();
            if revision==self.revision{self.dirty=None;}
        }else if self.pending.is_some(){self.pending=None;}
        self.applied=Some(value);matched
    }
}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub struct ChargeRange{pub start:u8,pub end:u8}
impl ChargeRange{
    pub fn valid(self)->bool{(30..=95).contains(&self.start)&&self.end<=100&&self.end>=self.start+5}
    pub fn with_start(self,start:u8)->Self{let start=start.clamp(30,95);Self{start,end:self.end.max(start+5).min(100)}}
    pub fn with_end(self,end:u8)->Self{let end=end.clamp(40,100);Self{start:self.start.min(end-5).max(30),end}}
}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub struct GpuOffsets{pub core:i32,pub memory:i32}
impl GpuOffsets{pub fn valid(self)->bool{(0..=200).contains(&self.core)&&(0..=500).contains(&self.memory)}}
#[derive(Debug,Default)]
pub struct PageDrafts{pub charge:Draft<ChargeRange>,pub gpu_offsets:Draft<GpuOffsets>}
#[cfg(test)]mod tests{
    use super::*;
    #[test]fn old_readbacks_do_not_revert_dirty_range(){
        let mut d=Draft::default();d.observe_applied(1);d.edit(2);d.observe_applied(1);
        assert_eq!(d.value(),Some(&2));assert!(d.is_dirty());
        let rev=d.revision();d.mark_submitted(rev,2);d.edit(3);
        assert!(d.observe_applied(2));assert_eq!(d.value(),Some(&3));assert_eq!(d.applied(),Some(&2));
        d.mark_submitted(d.revision(),3);assert!(!d.observe_applied(2));assert!(d.is_dirty());
        d.mark_submitted(d.revision(),3);assert!(d.observe_applied(3));assert!(!d.is_dirty());
    }
    #[test]fn ranges_follow_existing_slider_limits(){
        let r=ChargeRange{start:40,end:70};
        assert_eq!(r.with_start(98),ChargeRange{start:95,end:100});
        assert_eq!(r.with_end(35),ChargeRange{start:35,end:40});
        assert!(!ChargeRange{start:70,end:74}.valid());assert!(GpuOffsets{core:200,memory:500}.valid());
    }
}
