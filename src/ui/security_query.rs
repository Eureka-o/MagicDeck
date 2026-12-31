//! Single-flight cache for on-demand security reads, independent of WinUI.
use std::time::{Duration, Instant, SystemTime};

#[derive(Debug)]
pub(super) struct Success<T> {
    pub(super) value: T,
    pub(super) at: Instant,
    pub(super) wall: SystemTime,
}

#[derive(Debug, Clone, Copy)]
struct Flight {
    id: u64,
    timed_out: bool,
}

pub(super) struct Query<T, E> {
    seq: u64,
    flight: Option<Flight>,
    pub(super) last_success: Option<Success<T>>,
    pub(super) error: Option<E>,
    completed: Option<Instant>,
    dirty: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Finish {
    Ignored,
    Applied,
    RetryDirty,
}

impl<T, E> Default for Query<T, E> {
    fn default() -> Self {
        Self {
            seq: 0,
            flight: None,
            last_success: None,
            error: None,
            completed: None,
            dirty: true,
        }
    }
}

impl<T, E> Query<T, E> {
    pub(super) fn is_running(&self) -> bool {
        self.flight.is_some()
    }

    pub(super) fn waiting(&self) -> bool {
        self.flight.is_some_and(|flight| !flight.timed_out)
    }

    pub(super) fn needs_refresh(&self, now: Instant, ttl: Duration) -> bool {
        self.dirty || self.completed.is_none_or(|at| now.saturating_duration_since(at) >= ttl)
    }

    pub(super) fn fresh_success(&self, now: Instant, ttl: Duration) -> Option<&Success<T>> {
        self.last_success.as_ref().filter(|s| {
            !self.dirty && self.error.is_none() && !self.waiting()
                && now.saturating_duration_since(s.at) < ttl
        })
    }

    pub(super) fn current_success(&self) -> Option<&Success<T>> {
        self.last_success.as_ref().filter(|_| {
            !self.dirty && self.error.is_none() && !self.waiting()
        })
    }

    pub(super) fn invalidate(&mut self) {
        self.dirty = true;
    }

    pub(super) fn begin(&mut self) -> Option<u64> {
        if self.is_running() {
            return None;
        }
        self.seq = self.seq.wrapping_add(1);
        let id = self.seq;
        self.flight = Some(Flight { id, timed_out: false });
        self.dirty = false;
        self.error = None;
        Some(id)
    }

    pub(super) fn timeout(&mut self, id: u64, now: Instant, error: E) -> bool {
        let Some(flight) = self.flight.as_mut() else { return false };
        if flight.id != id || flight.timed_out {
            return false;
        }
        // The OS operation may still be blocked. Do not free the flight slot
        // or allow another thread until its original completion arrives.
        flight.timed_out = true;
        self.error = Some(error);
        self.completed = Some(now);
        true
    }

    pub(super) fn finish(
        &mut self,
        id: u64,
        now: Instant,
        wall: SystemTime,
        result: Result<T, E>,
    ) -> Finish {
        let Some(flight) = self.flight else { return Finish::Ignored; };
        if flight.id != id {
            return Finish::Ignored;
        }
        self.flight = None;
        if self.dirty {
            return Finish::RetryDirty;
        }
        if flight.timed_out {
            // Preserve the timeout; a late result must not pretend to be fresh.
            return Finish::Applied;
        }
        self.completed = Some(now);
        match result {
            Ok(value) => {
                self.last_success = Some(Success { value, at: now, wall });
                self.error = None;
            }
            Err(error) => self.error = Some(error),
        }
        Finish::Applied
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const TTL: Duration = Duration::from_secs(60);
    type Q = Query<u8, &'static str>;

    #[test]
    fn refresh_once_then_cache_expires() {
        let now = Instant::now();
        let mut q = Q::default();
        assert!(q.needs_refresh(now, TTL));
        let id = q.begin().unwrap();
        assert_eq!(q.begin(), None);
        assert_eq!(q.finish(id, now, SystemTime::now(), Ok(7)), Finish::Applied);
        assert_eq!(q.fresh_success(now, TTL).unwrap().value, 7);
        assert!(!q.needs_refresh(now + Duration::from_secs(59), TTL));
        assert!(q.needs_refresh(now + TTL, TTL));
        assert!(q.fresh_success(now + TTL, TTL).is_none());
    }

    #[test]
    fn timeout_owns_slot_until_late_worker_finishes() {
        let now = Instant::now();
        let mut q = Q::default();
        let id = q.begin().unwrap();
        assert!(q.timeout(id, now, "timeout"));
        assert!(!q.waiting());
        assert!(q.is_running());
        assert_eq!(q.begin(), None);
        assert_eq!(q.finish(id, now, SystemTime::now(), Ok(8)), Finish::Applied);
        assert!(!q.is_running());
        assert_eq!(q.error, Some("timeout"));
        assert!(q.current_success().is_none());
        let next = q.begin().unwrap();
        assert_ne!(next, id);
        assert_eq!(q.finish(id, now, SystemTime::now(), Ok(9)), Finish::Ignored);
        assert!(q.is_running());
    }

    #[test]
    fn changed_state_coalesces_and_discards_old_result() {
        let now = Instant::now();
        let mut q = Q::default();
        let old = q.begin().unwrap();
        q.invalidate();
        q.invalidate();
        assert_eq!(q.begin(), None);
        assert_eq!(q.finish(old, now, SystemTime::now(), Ok(1)), Finish::RetryDirty);
        assert!(q.current_success().is_none());
        let next = q.begin().unwrap();
        assert_eq!(q.finish(next, now, SystemTime::now(), Ok(2)), Finish::Applied);
        assert_eq!(q.current_success().unwrap().value, 2);
    }

    #[test]
    fn failure_keeps_previous_success_only_as_history() {
        let now = Instant::now();
        let mut q = Q::default();
        let id = q.begin().unwrap();
        q.finish(id, now, SystemTime::now(), Ok(4));
        let id = q.begin().unwrap();
        q.finish(id, now, SystemTime::now(), Err("denied"));
        assert!(q.current_success().is_none());
        assert_eq!(q.last_success.as_ref().unwrap().value, 4);
        assert_eq!(q.error, Some("denied"));
    }
}
