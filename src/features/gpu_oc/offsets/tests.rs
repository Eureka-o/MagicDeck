use super::*;
use std::{cell::Cell, rc::Rc};

const GPU: [u32; 4] = [1, 2, 3, 4];
const BEFORE: Pair = (-37_501, 620_125);
const TARGET: Pair = (75_000, 225_000);
const PARTIAL: Pair = (TARGET.0, BEFORE.1);
const MANUAL: Pair = (42_000, 101_000);

#[derive(Default)]
struct Log {
    record: Rc<Cell<Option<Pending>>>,
    saves: usize,
    fail_at: usize,
    lose_write: bool,
}

impl Journal for Log {
    fn load(&self) -> Result<Option<Pending>, String> {
        Ok(self.record.get())
    }

    fn store(&mut self, pending: Option<Pending>) -> Result<(), String> {
        self.saves += 1;
        if self.saves == self.fail_at {
            return Err("registry unavailable".into());
        }
        if !self.lose_write {
            self.record.set(pending);
        }
        Ok(())
    }
}

#[derive(Default)]
struct MockGpu {
    record: Rc<Cell<Option<Pending>>>,
    current: Pair,
    reads: usize,
    offline_from: Option<usize>,
    manual_at: Option<(usize, Pair)>,
    writes: Vec<(u32, i32)>,
    fail: Vec<usize>,
    ignored: usize,
    fail_after_change: usize,
}

impl Driver for MockGpu {
    fn identity(&self) -> Result<[u32; 4], String> {
        Ok(GPU)
    }

    fn read(&mut self) -> Result<Clocks, String> {
        self.reads += 1;
        if self.offline_from.is_some_and(|n| self.reads >= n) {
            return Err("offline".into());
        }
        if let Some((_, pair)) = self.manual_at.filter(|(n, _)| *n == self.reads) {
            self.current = pair;
        }
        Ok((Clock::fixture(GRAPHICS, self.current.0), Clock::fixture(MEMORY, self.current.1)))
    }

    fn set(&mut self, domain: u32, value: i32) -> Result<(), String> {
        let pending = self.record.get().expect("no write without a committed journal");
        assert!(domain == GRAPHICS || (domain == MEMORY && pending.phase != Phase::Core));
        self.writes.push((domain, value));
        let n = self.writes.len();
        if self.fail.contains(&n) {
            return Err("write failed".into());
        }
        if n == self.ignored {
            return Ok(());
        }
        if domain == GRAPHICS {
            self.current.0 = value;
        } else {
            self.current.1 = value;
        }
        if n == self.fail_after_change {
            return Err("late driver error".into());
        }
        Ok(())
    }
}

fn rig(current: Pair) -> (MockGpu, Log) {
    let log = Log::default();
    (MockGpu { record: log.record.clone(), current, ..MockGpu::default() }, log)
}

#[test]
fn gpu_memory_failure_restores_previous_core() {
    for expected in [Some(BEFORE), None] { // session and permanent requests
        let (mut gpu, mut log) = rig(BEFORE);
        gpu.fail = vec![2];
        assert!(apply(&mut gpu, &mut log, expected, TARGET).is_err());
        assert_eq!(gpu.writes, [(GRAPHICS, TARGET.0), (MEMORY, TARGET.1), (GRAPHICS, BEFORE.0)]);
        assert_eq!(gpu.current, BEFORE);
        assert_eq!(log.record.get(), None);
    }
}

#[test]
fn rollback_failure_keeps_exact_pending_pair_for_restart() {
    let (mut gpu, mut log) = rig(BEFORE);
    gpu.fail = vec![2, 3];
    assert!(apply(&mut gpu, &mut log, Some(BEFORE), TARGET).is_err());
    assert_eq!(gpu.current, PARTIAL);
    let pending = log.record.get().unwrap();
    assert_eq!((pending.before, pending.target), (BEFORE, TARGET));
    assert!(apply(&mut gpu, &mut log, Some(PARTIAL), MANUAL).is_err());
    assert_eq!(gpu.writes.len(), 3);
    let saved = serde_json::to_string(&pending).unwrap();
    restore(&mut gpu, &mut log, serde_json::from_str(&saved).unwrap()).unwrap();
    assert_eq!(gpu.current, BEFORE);
    assert_eq!(log.record.get(), None);
}

#[test]
fn late_memory_error_and_failed_memory_undo_still_restore_core() {
    let (mut gpu, mut log) = rig(BEFORE);
    gpu.fail_after_change = 2;
    gpu.fail = vec![4];
    assert!(apply(&mut gpu, &mut log, Some(BEFORE), TARGET).is_err());
    assert_eq!(gpu.current, (BEFORE.0, TARGET.1));
    let pending = log.record.get().unwrap();
    assert_eq!(pending.phase, Phase::Undo);
    restore(&mut gpu, &mut log, pending).unwrap();
    assert_eq!(gpu.current, BEFORE);
    assert_eq!(log.record.get(), None);
}

#[test]
fn verified_pair_is_reverted_if_the_pending_record_cannot_be_cleared() {
    let (mut gpu, mut log) = rig(BEFORE);
    log.fail_at = 3;
    assert!(apply(&mut gpu, &mut log, None, TARGET).is_err());
    assert_eq!(gpu.current, BEFORE);
    assert_eq!(log.record.get(), None);
}

#[test]
fn readback_failure_never_guesses_or_loses_pending_state() {
    let (mut gpu, mut log) = rig(BEFORE);
    gpu.offline_from = Some(1);
    assert!(apply(&mut gpu, &mut log, None, TARGET).is_err());
    assert!(gpu.writes.is_empty());
    gpu.reads = 0;
    gpu.offline_from = Some(3); // after the core write
    assert!(apply(&mut gpu, &mut log, None, TARGET).is_err());
    let pending = log.record.get().unwrap();
    assert_eq!(pending.phase, Phase::Core);
    assert!(restore(&mut gpu, &mut log, pending).is_err());
    assert_eq!(gpu.writes, [(GRAPHICS, TARGET.0)]);
    assert_eq!(log.record.get(), Some(pending));
    gpu.offline_from = None;
    restore(&mut gpu, &mut log, pending).unwrap();
    assert_eq!(gpu.current, BEFORE);
}

#[test]
fn no_mutation_without_journal_commit_and_readback() {
    for lost in [false, true] {
        let (mut gpu, mut log) = rig(BEFORE);
        log.lose_write = lost;
        log.fail_at = if lost { 0 } else { 1 };
        assert!(apply(&mut gpu, &mut log, None, TARGET).is_err());
        assert!(gpu.writes.is_empty());
    }
    let (mut gpu, mut log) = rig(BEFORE);
    log.fail_at = 2;
    assert!(apply(&mut gpu, &mut log, None, TARGET).is_err());
    assert_eq!(gpu.writes, [(GRAPHICS, TARGET.0), (GRAPHICS, BEFORE.0)]);
    assert_eq!(gpu.current, BEFORE);
}

#[test]
fn driver_success_without_effect_and_late_errors_are_compensated() {
    for write in [1, 2] {
        for ignored in [true, false] {
            let (mut gpu, mut log) = rig(BEFORE);
            if ignored {
                gpu.ignored = write;
            } else {
                gpu.fail_after_change = write;
            }
            assert!(apply(&mut gpu, &mut log, Some(BEFORE), TARGET).is_err());
            assert_eq!(gpu.current, BEFORE);
            assert_eq!(log.record.get(), None);
        }
    }
}

#[test]
fn mismatches_before_and_between_writes_preserve_manual_values() {
    for (read, manual) in [(1, MANUAL), (2, MANUAL), (4, MANUAL), (2, PARTIAL), (4, TARGET)] {
        let (mut gpu, mut log) = rig(BEFORE);
        gpu.manual_at = Some((read, manual));
        assert!(apply(&mut gpu, &mut log, Some(BEFORE), TARGET).is_err());
        assert_eq!(gpu.current, manual);
        assert_eq!(gpu.writes.len(), if read == 4 { 1 } else { 0 });
        assert_eq!(log.record.get(), None);
    }
}

#[test]
fn recovery_only_owns_a_reachable_pair_on_the_same_adapter() {
    let p = Pending { gpu: GPU, before: BEFORE, target: TARGET, phase: Phase::Core };
    for current in [MANUAL, TARGET, (BEFORE.0, TARGET.1)] {
        let (mut gpu, mut log) = rig(current);
        log.record.set(Some(p));
        assert!(restore(&mut gpu, &mut log, p).is_err());
        assert!(gpu.writes.is_empty());
        assert_eq!(log.record.get(), None);
    }
    for invalid in [
        Pending { gpu: [9; 4], ..p },
        Pending { before: (i32::MAX, BEFORE.1), ..p },
        Pending { target: (TARGET.0, i32::MIN), ..p },
    ] {
        let (mut gpu, mut log) = rig(PARTIAL);
        log.record.set(Some(invalid));
        assert!(restore(&mut gpu, &mut log, invalid).is_err());
        assert!(gpu.writes.is_empty());
        assert_eq!(log.record.get(), Some(invalid));
    }
}

#[test]
fn exact_restore_and_explicit_reapply_use_verified_driver_values() {
    let (mut gpu, mut log) = rig(TARGET);
    apply(&mut gpu, &mut log, None, TARGET).unwrap();
    assert_eq!(gpu.writes, [(GRAPHICS, TARGET.0), (MEMORY, TARGET.1)]);
    apply(&mut gpu, &mut log, Some(TARGET), BEFORE).unwrap();
    assert_eq!(gpu.current, BEFORE);
    assert_eq!(log.record.get(), None);
    let count = gpu.writes.len();
    assert!(apply(&mut gpu, &mut log, Some(BEFORE), (TARGET.0, i32::MAX)).is_err());
    assert_eq!(gpu.writes.len(), count);
}
