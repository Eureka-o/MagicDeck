//! Compare complete P0 pairs, including the untouched domain at every step.
use super::pstates::{Clock, GRAPHICS, MEMORY};
use serde::{Deserialize, Serialize};

type Pair = (i32, i32);
type Clocks = (Clock, Clock);

pub(super) trait Driver {
    fn identity(&self) -> Result<[u32; 4], String>;
    fn read(&mut self) -> Result<Clocks, String>;
    fn set(&mut self, domain: u32, delta: i32) -> Result<(), String>;
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
enum Phase {
    Core,
    Memory,
    // A memory call changed the device even though the transaction failed.
    // Restore the core first, then retry memory independently if needed.
    Undo,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pending {
    gpu: [u32; 4],
    before: Pair,
    target: Pair,
    phase: Phase,
}

pub(super) trait Journal {
    fn load(&self) -> Result<Option<Pending>, String>;
    fn store(&mut self, pending: Option<Pending>) -> Result<(), String>;

    fn commit(&mut self, pending: Pending) -> Result<(), String> {
        self.store(Some(pending))?;
        if self.load()? != Some(pending) {
            return Err("GPU recovery record verification failed".into());
        }
        Ok(())
    }
}

fn deltas(clocks: Clocks) -> Pair {
    (clocks.0.delta, clocks.1.delta)
}

pub(super) fn live(driver: &mut impl Driver) -> Result<Pair, String> {
    driver.read().map(deltas)
}

fn configured(pair: Pair) -> bool {
    pair.0 % 1000 == 0 && pair.1 % 1000 == 0 && super::valid_mhz((pair.0 / 1000, pair.1 / 1000))
}

fn validate(clocks: Clocks, before: Pair, target: Pair) -> Result<(), String> {
    // One endpoint must be an application setting. The other may be an exact
    // external baseline, including negative and fractional-MHz deltas.
    if !configured(before) && !configured(target) {
        return Err("GPU transition has no valid application setting".into());
    }
    for (clock, from, to) in [(clocks.0, before.0, target.0), (clocks.1, before.1, target.1)] {
        if !clock.contains(from) || !clock.contains(to) || (from != to && !clock.editable()) {
            return Err("GPU offset outside editable NVAPI P0 range".into());
        }
    }
    Ok(())
}

#[derive(PartialEq)]
enum Step {
    Verified,
    LostOwnership,
}

fn step(driver: &mut impl Driver, from: Pair, to: Pair, domain: u32) -> Result<Step, String> {
    let clocks = driver.read()?;
    if deltas(clocks) != from {
        return Ok(Step::LostOwnership);
    }
    let (clock, value) = if domain == GRAPHICS { (clocks.0, to.0) } else { (clocks.1, to.1) };
    if !clock.editable() || !clock.contains(value) {
        return Err(format!("P0 domain {domain} no longer permits requested delta"));
    }
    let result = driver.set(domain, value);
    let observed = live(driver)?;
    if observed != from && observed != to {
        return Ok(Step::LostOwnership);
    }
    result?;
    if observed != to {
        return Err(format!("P0 domain {domain} write verification failed"));
    }
    Ok(Step::Verified)
}

fn relinquish(journal: &mut impl Journal) -> Result<(), String> {
    // Even if a manual value later happens to match our target, it isn't ours.
    journal.store(None)?;
    Err("GPU offsets changed externally; discarded stale restore".into())
}

pub(super) fn restore(
    driver: &mut impl Driver,
    journal: &mut impl Journal,
    p: Pending,
) -> Result<(), String> {
    if driver.identity()? != p.gpu {
        return Err("Pending GPU restore belongs to a different adapter".into());
    }
    let clocks = driver.read()?;
    let current = deltas(clocks);
    if current == p.before {
        return journal.store(None);
    }
    let partial = (p.target.0, p.before.1);
    let owned = match p.phase {
        Phase::Core => current == partial,
        Phase::Memory => current == partial || current == p.target,
        Phase::Undo => current == p.target || current == (p.before.0, p.target.1),
    };
    if !owned {
        return relinquish(journal);
    }
    validate(clocks, p.before, p.target)?;
    let core_restored = (p.before.0, current.1);
    if current != core_restored {
        if current.1 != p.before.1 && p.phase != Phase::Undo {
            journal.commit(Pending { phase: Phase::Undo, ..p })?;
        }
        if step(driver, current, core_restored, GRAPHICS)? == Step::LostOwnership {
            return relinquish(journal);
        }
    }
    if core_restored != p.before && step(driver, core_restored, p.before, MEMORY)? == Step::LostOwnership {
        return relinquish(journal);
    }
    journal.store(None)
}

pub(super) fn apply(
    driver: &mut impl Driver,
    journal: &mut impl Journal,
    expected: Option<Pair>,
    target: Pair,
) -> Result<(), String> {
    if journal.load()?.is_some() {
        return Err("GPU restore pending; recover it before applying offsets".into());
    }
    let clocks = driver.read()?;
    let before = deltas(clocks);
    if expected.is_some_and(|pair| pair != before) {
        return Err(format!("Live GPU offsets changed to {before:?} kHz"));
    }
    validate(clocks, before, target)?;
    // Explicit MHz requests reapply both editable domains even after a driver
    // reset. Session changes only touch domains that need changing.
    let core = before.0 != target.0 || (expected.is_none() && clocks.0.editable());
    let mem = before.1 != target.1 || (expected.is_none() && clocks.1.editable());
    if !core && !mem {
        return Ok(());
    }

    let phase = if core { Phase::Core } else { Phase::Memory };
    let mut p = Pending { gpu: driver.identity()?, before, target, phase };
    journal.commit(p)?;
    let partial = (target.0, before.1);
    let result = (|| -> Result<Step, String> {
        if core && step(driver, before, partial, GRAPHICS)? == Step::LostOwnership {
            return Ok(Step::LostOwnership);
        }
        if mem {
            if core {
                let armed = Pending { phase: Phase::Memory, ..p };
                journal.commit(armed)?;
                p = armed;
            }
            if step(driver, partial, target, MEMORY)? == Step::LostOwnership {
                return Ok(Step::LostOwnership);
            }
        }
        journal.store(None)?;
        Ok(Step::Verified)
    })();
    match result {
        Ok(Step::Verified) => Ok(()),
        Ok(Step::LostOwnership) => relinquish(journal),
        // Even a failed driver call can have side effects. Re-read before
        // compensation. Read or rollback errors leave the journal for retry.
        Err(e) => match restore(driver, journal, p) {
            Ok(()) => Err(format!("{e}; previous GPU offsets verified")),
            Err(recovery) => Err(format!("{e}; GPU recovery: {recovery}")),
        },
    }
}

#[cfg(test)]
mod tests;
