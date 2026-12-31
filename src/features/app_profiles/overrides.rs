//! Game-owned changes are write-ahead logged before crossing a hardware boundary.
//! A field stays relinquished for the rest of the continuous session after a
//! conflicting observation. A failed read never counts as a conflicting value.
use super::*;
use crate::features::{gpu_mux, gpu_oc};
use crate::native::win32;
use performance_mode::HunterControl;
use power_tuning::{TurboTarget, TurboValues};

const VERSION: u32 = 2;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Change<T> {
    before: T,
    applied: T,
    writing: Option<T>,
    partial: Option<T>,
    #[serde(default = "Vec::new", skip_serializing_if = "Vec::is_empty")]
    extra_partials: Vec<T>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Field<T> {
    change: Option<Change<T>>,
    manual: bool,
}

impl<T> Default for Field<T> {
    fn default() -> Self {
        Self {
            change: None,
            manual: false,
        }
    }
}

impl<T: Clone + Eq> Field<T> {
    fn owned(before: T, applied: T) -> Self {
        Self {
            change: Some(Change {
                before,
                applied,
                writing: None,
                partial: None,
                extra_partials: Vec::new(),
            }),
            manual: false,
        }
    }

    fn confirmed(&self) -> Option<&T> {
        self.change
            .as_ref()
            .filter(|c| c.writing.is_none())
            .map(|c| &c.applied)
    }

    fn relinquish(&mut self) {
        self.change = None;
        self.manual = true;
    }

    /// The second observation is inside each device's compare-and-write operation.
    /// Keep the prior value and target until the result has actually been observed.
    fn reconcile(
        &mut self,
        desired: Option<T>,
        read: impl Fn() -> Option<T>,
        write: impl FnOnce(&T, &T) -> Result<(), String>,
        intermediates: impl FnOnce(&T, &T) -> Vec<T>,
        mut persist: impl FnMut(&Self) -> Result<(), String>,
    ) -> Result<(), String> {
        if self.manual || (desired.is_none() && self.change.is_none()) {
            return Ok(());
        }
        let current = read().ok_or("Current value unavailable")?;
        if let Some(c) = self.change.as_ref() {
            let matches_partial = c.partial.as_ref() == Some(&current)
                || c.extra_partials.iter().any(|p| p == &current);
            if current != c.applied && c.writing.as_ref() != Some(&current) && !matches_partial {
                self.relinquish();
                return persist(self);
            }
        }
        let before = self
            .change
            .as_ref()
            .map_or_else(|| current.clone(), |c| c.before.clone());
        let restoring = desired.is_none();
        let target = desired.unwrap_or_else(|| before.clone());
        if current != target {
            let mut partials = intermediates(&current, &target).into_iter();
            let partial = partials.next();
            let extra_partials = partials.collect();
            self.change = Some(Change {
                before: before.clone(),
                applied: current.clone(),
                writing: Some(target.clone()),
                partial,
                extra_partials,
            });
            persist(self)?;
            write(&current, &target)?;
            if read().as_ref() != Some(&target) {
                return Err("Write not confirmed; retaining recovery intent".into());
            }
        } else if !restoring && self.confirmed() == Some(&current) {
            return Ok(());
        }
        // Remember even a matching initial value. Changing it in-game still
        // counts as manual takeover if the next profile asks for a different one.
        *self = if restoring {
            Self::default()
        } else {
            Self::owned(before, target)
        };
        persist(self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ColorPreference {
    value: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RecoveryJournal {
    version: u32,
    tray_pid: u32,
    generation: u64,
    pub(super) game_pid: u32,
    pub(super) game_exe: String,
    game_created: Option<u64>,
    performance: Field<String>,
    hunter: Field<HunterControl>,
    refresh: Field<u32>,
    color: Field<ColorPreference>,
    scheme: Field<String>,
    turbo_target: Option<TurboTarget>,
    turbo: Field<TurboValues>,
    nv_power: Field<u32>,
    gpu: Field<gpu_oc::LiveOffsets>,
    // A pre-v2 journal has no reliable before/after offsets. Retain the
    // unresolved indication and never translate it to a write of (0, 0).
    legacy_gpu_unknown: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyJournal {
    tray_pid: u32,
    game_pid: u32,
    gpu_oc_applied: bool,
    prev_nv_power_mode: Option<String>,
    prev_power_scheme_guid: Option<String>,
    pre_refresh_hz: Option<u32>,
    applied_refresh_hz: Option<u32>,
    pre_perf_mode: Option<String>,
    applied_perf_mode: Option<String>,
}

fn from_legacy_pair<T: Clone + Eq>(before: Option<T>, applied: Option<T>) -> Field<T> {
    match (before, applied) {
        (Some(b), Some(a)) => Field::owned(b, a),
        _ => Field::default(),
    }
}

impl RecoveryJournal {
    fn decode(raw: &str) -> Result<Self, String> {
        let value: serde_json::Value = serde_json::from_str(raw).map_err(|e| e.to_string())?;
        if value.get("version").is_some() {
            let j: Self = serde_json::from_value(value).map_err(|e| e.to_string())?;
            if j.version != VERSION {
                return Err("Unknown game recovery journal version".into());
            }
            return Ok(j);
        }
        let v: LegacyJournal = serde_json::from_value(value).map_err(|e| e.to_string())?;
        let mut j = Self {
            tray_pid: v.tray_pid,
            game_pid: v.game_pid,
            performance: from_legacy_pair(v.pre_perf_mode, v.applied_perf_mode),
            refresh: from_legacy_pair(v.pre_refresh_hz, v.applied_refresh_hz),
            legacy_gpu_unknown: v.gpu_oc_applied,
            ..Self::default()
        };
        // Legacy v1 entries stored a power scheme GUID rather than an overlay mode name.
        j.scheme.manual = v.prev_power_scheme_guid.is_some();
        // The old NV mode was a saved UI label, not a measured driver DWORD.
        // Do not infer a live baseline (such as Adaptive = 0) from that label.
        j.nv_power.manual = v.prev_nv_power_mode.is_some();
        j.gpu.manual = v.gpu_oc_applied;
        // Old gear metadata was a persistent preference, without a confirmed
        // applied command. It cannot authorize an SPPM write after a restart.
        Ok(j)
    }

    pub(super) fn load() -> Result<Option<Self>, String> {
        registry::read_hkcu_string_checked(H_SUPER_KEY, GAME_MODE_RECOVERY_JOURNAL_KEY)?
            .as_deref()
            .map(Self::decode)
            .transpose()
    }

    fn owner(&self) -> (u32, u64) {
        (self.tray_pid, self.generation)
    }

    fn has_recoverable_override(&self) -> bool {
        self.legacy_gpu_unknown || self.has_pending_fields()
    }

    pub(super) fn blocks_automatic_replay(&self) -> bool {
        self.game_pid != 0 || self.has_pending_fields()
    }

    fn has_pending_fields(&self) -> bool {
        self.performance.change.is_some()
            || self.hunter.change.is_some()
            || self.refresh.change.is_some()
            || self.color.change.is_some()
            || self.scheme.change.is_some()
            || self.turbo.change.is_some()
            || self.nv_power.change.is_some()
            || self.gpu.change.is_some()
    }

    fn save_owned(&self, previous: (u32, u64)) -> Result<(), String> {
        // The tray is the sole writer. Startup, the coordinator and final shutdown
        // cannot overlap. Check the persisted owner even when deleting an empty log.
        let _guard = crate::native::named_mutex::Guard::acquire(GAME_SETTINGS_MUTEX, 30_000)?;
        let current = Self::load()?;
        if current.is_none() && self.game_pid == 0 && !self.has_recoverable_override() {
            return Ok(());
        }
        if !Self::owner_matches(current.as_ref(), previous) {
            return Err("Stale game recovery generation".into());
        }
        let raw = (self.game_pid != 0 || self.has_recoverable_override())
            .then(|| serde_json::to_string(self))
            .transpose()
            .map_err(|e| e.to_string())?;
        registry::write_hkcu_string(H_SUPER_KEY, GAME_MODE_RECOVERY_JOURNAL_KEY, raw.as_deref())
    }

    fn owner_matches(current: Option<&Self>, previous: (u32, u64)) -> bool {
        current.map(Self::owner).unwrap_or_default() == previous
    }

    fn save(&self) -> Result<(), String> {
        self.save_owned(self.owner())
    }

    pub(super) fn bind(&mut self, pid: u32, exe: &str, generation: u64) -> Result<(), String> {
        let next = self.rebound(pid, exe, generation, process_creation_time(pid));
        next.save_owned(self.owner())?;
        *self = next;
        Ok(())
    }

    fn rebound(&self, pid: u32, exe: &str, generation: u64, created: Option<u64>) -> Self {
        let mut next = self.clone();
        next.version = VERSION;
        next.tray_pid = std::process::id();
        next.generation = generation;
        next.game_pid = pid;
        next.game_exe = exe.to_owned();
        next.game_created = created.or_else(|| {
            (pid == self.game_pid)
                .then_some(self.game_created)
                .flatten()
        });
        next
    }

    pub(super) fn matches_process(&self, alive: bool, creation: Option<u64>) -> bool {
        self.game_pid > 4
            && alive
            && !matches!(
                (self.game_created, creation), (Some(old), Some(now)) if old != now
            )
    }

    fn update<T: Eq + Clone>(
        &mut self,
        select: fn(&mut Self) -> &mut Field<T>,
        desired: Option<T>,
        read: impl Fn() -> Option<T>,
        write: impl FnOnce(&T, &T) -> Result<(), String>,
        partial: impl FnOnce(&T, &T) -> Option<T>,
    ) -> Result<(), String> {
        let mut field = select(self).clone();
        field.reconcile(
            desired,
            read,
            write,
            |a, b| partial(a, b).into_iter().collect(),
            |state| {
                let mut next = self.clone();
                *select(&mut next) = state.clone();
                next.save()?;
                *self = next;
                Ok(())
            },
        )
    }

    pub(super) fn applied_mode(&self) -> Option<String> {
        self.performance.confirmed().cloned()
    }

    pub(super) fn applied_gear(&self) -> Option<u8> {
        self.hunter.confirmed().map(|value| value.gear)
    }

    pub(super) fn has_runtime(&self) -> bool {
        self.gpu.change.is_some() || self.nv_power.change.is_some() || self.scheme.change.is_some()
    }

    fn sync_hunter(&mut self, gear: Option<u8>) -> Result<(), String> {
        if self.hunter.manual || (gear.is_none() && self.hunter.change.is_none()) {
            return Ok(());
        }
        let desired = match gear {
            Some(g) => Some(
                performance_mode::read_hunter_control()
                    .ok_or("No confirmed Hunter command or explicit preference")?
                    .with_gear(g),
            ),
            None => None,
        };
        self.update(
            |j| &mut j.hunter,
            desired,
            performance_mode::read_hunter_control,
            performance_mode::write_game_gear,
            |_, _| None,
        )
    }

    fn sync_performance(&mut self, mode: Option<&str>, gear: Option<u8>) -> Result<(), String> {
        if self.performance.manual
            || (mode.is_none() && self.performance.change.is_none() && self.hunter.change.is_none())
        {
            return Ok(());
        }
        let live = performance_mode::read_live_mode().ok_or("BIOS performance mode unavailable")?;
        if self.hunter.change.is_some() && live != "Hunter" {
            // Never re-enter Hunter just to restore its gear.
            self.hunter.relinquish();
            self.performance.relinquish();
            return self.save();
        }
        if self.hunter.change.is_some() && (mode != Some("Hunter") || gear.is_none()) {
            self.sync_hunter(None)?;
        }
        if self.hunter.manual && live == "Hunter" {
            self.performance.relinquish();
            return self.save();
        }
        let desired = mode
            .map(|s| {
                performance_mode::encode_state(s)
                    .ok()
                    .and_then(performance_mode::decode_state)
                    .map(str::to_owned)
                    .ok_or("Invalid game performance mode")
            })
            .transpose()?;
        self.update(
            |j| &mut j.performance,
            desired,
            performance_mode::read_live_mode,
            |old, new| performance_mode::write_game_mode(old, new),
            |_, _| None,
        )?;
        if mode == Some("Hunter") && self.performance.confirmed().is_some_and(|s| s == "Hunter") {
            self.sync_hunter(gear)?;
        }
        Ok(())
    }

    fn sync_scheme(&mut self, enabled: bool) -> Result<(), String> {
        let read = || win32::get_power_overlay_mode().map(str::to_owned);
        self.update(
            |j| &mut j.scheme,
            enabled.then(|| "Performance".to_owned()),
            read,
            |old, new| {
                if read().as_ref() != Some(old) {
                    return Err("Windows power overlay changed before write".into());
                }
                let _own = power_tuning::OwnPowerWriteGuard::enter();
                if enabled {
                    game_tuning::apply_ac_perf_plan_ephemeral()
                        .ok_or("Cannot apply Performance power overlay")?;
                    Ok(())
                } else {
                    win32::set_power_overlay_mode(new)
                }
            },
            |_, _| None,
        )
    }

    fn sync_turbo_with(
        &mut self,
        desired: Option<(TurboTarget, TurboValues)>,
        read: impl Fn(&TurboTarget) -> Option<TurboValues>,
        write: impl Fn(&TurboTarget, TurboValues, TurboValues) -> Result<(), String>,
        mut save: impl FnMut(&Self) -> Result<(), String>,
    ) -> Result<(), String> {
        if self.turbo.manual {
            return Ok(());
        }
        let mut sync = |j: &mut Self, key: &TurboTarget, values| {
            let mut field = j.turbo.clone();
            field.reconcile(
                values,
                || read(key),
                |a, b| write(key, *a, *b),
                |a, b| {
                    let after_boost = TurboValues::partial_after_boost(*a, *b);
                    let mut partials = vec![after_boost];
                    if a.freq1.is_some() || b.freq1.is_some() {
                        let after_freq0 = TurboValues::partial_after_freq0(*a, *b);
                        if after_freq0 != after_boost {
                            partials.push(after_freq0);
                        }
                    }
                    partials
                },
                |state| {
                    let mut next = j.clone();
                    next.turbo = state.clone();
                    next.turbo_target = state.change.as_ref().map(|_| key.clone());
                    save(&next)?;
                    *j = next;
                    Ok(())
                },
            )
        };
        if let Some(old) = self.turbo_target.clone() {
            if desired.as_ref().map(|(key, _)| key) != Some(&old) {
                // The original GUID and AC/DC side remain authoritative, even
                // after the user changed the active plan. Finish them first.
                sync(self, &old, None)?;
            }
        }
        if let Some((key, values)) = desired {
            if !self.turbo.manual {
                sync(self, &key, Some(values))?;
            }
        }
        Ok(())
    }

    fn sync_turbo(&mut self, mode: Option<&str>) -> Result<(), String> {
        let desired = match mode {
            Some(mode) => {
                let key =
                    TurboTarget::current().ok_or("Cannot determine turbo scheme and power side")?;
                let has_freq1 = key.read().and_then(|v| v.freq1).is_some();
                Some((key, TurboValues::from_mode(mode, has_freq1)?))
            }
            None => None,
        };
        let active = desired.as_ref().map(|(key, _)| key.clone());
        self.sync_turbo_with(
            desired,
            TurboTarget::read,
            |key, old, new| {
                if active.as_ref() == Some(key) && TurboTarget::current().as_ref() != Some(key) {
                    return Err("Active turbo target changed before write".into());
                }
                key.write(old, new)
            },
            Self::save,
        )
    }

    fn sync_refresh(&mut self, high: bool, hz: Option<u32>) -> Result<(), String> {
        let target = if high {
            Some(
                hz.or_else(|| win32::get_built_in_display_info().map(|i| i.highest_hz))
                    .filter(|hz| *hz > 1)
                    .ok_or("No available panel rate")?,
            )
        } else {
            None
        };
        let read = || {
            win32::get_built_in_display_info()?
                .current_hz
                .filter(|hz| *hz > 1)
        };
        self.update(
            |j| &mut j.refresh,
            target,
            read,
            |current, target| {
                if read() != Some(*current) {
                    return Err("Panel rate changed before write".into());
                }
                display::set_refresh_rate_ephemeral(*target)
            },
            |_, _| None,
        )
    }

    fn sync_color(&mut self, mode: Option<&str>) -> Result<(), String> {
        // Display.ColorMode is the entire backend for this preference. Preserve
        // absence as well as its exact DWORD; it is not a monitor ICC readout.
        let key = "Display.ColorMode";
        let read = || {
            Some(ColorPreference {
                value: registry::read_hkcu_dword_checked(H_SUPER_KEY, key).ok()?,
            })
        };
        let target = mode.map(|m| ColorPreference {
            value: Some(display::color_mode_to_dword(m)),
        });
        self.update(
            |j| &mut j.color,
            target,
            read,
            |old, new| {
                if read().as_ref() != Some(old) {
                    return Err("Display color preference changed".into());
                }
                registry::write_hkcu_dword(H_SUPER_KEY, key, new.value)
            },
            |_, _| None,
        )
    }

    fn sync_nv_power(&mut self, enabled: bool) -> Result<(), String> {
        self.update(
            |j| &mut j.nv_power,
            enabled.then_some(1),
            || gpu_oc::read_live_power_mode().ok().filter(|v| *v <= 5),
            |old, next| gpu_oc::set_live_power_mode(*old, *next),
            |_, _| None,
        )
    }

    pub(super) fn sync_gpu(&mut self, game: bool) -> Result<(), String> {
        if self.gpu.manual || (self.legacy_gpu_unknown && !game) {
            return Ok(());
        }
        let requested = game
            && registry::read_hkcu_dword_checked(H_SUPER_KEY, "GpuOc.ApplyOnGameMode")?
                .unwrap_or(0)
                != 0;
        if !requested && self.gpu.change.is_none() {
            return Ok(());
        }
        if registry::read_hkcu_dword_checked(H_SUPER_KEY, "GpuOc.ApplyOnBoot")?.unwrap_or(0) != 0 {
            if self.gpu.change.is_some() {
                self.gpu.relinquish();
                self.save()?;
            }
            return Ok(());
        }
        if !gpu_mux::read_status().is_dgpu_active() {
            return Err("Discrete GPU unavailable".into());
        }
        gpu_oc::recover_pending_offsets()?;
        let requested_khz = if requested
            && power_tuning::confirmed_power_source().ok_or("GPU power source unavailable")?
        {
            let khz = gpu_oc::configured_offsets_khz()?;
            (khz != (0, 0)).then_some(khz)
        } else {
            None
        };
        if requested_khz.is_none() && self.gpu.change.is_none() {
            return Ok(());
        }
        let adapter = match &self.gpu.change {
            Some(c) => c.before.adapter,
            None => gpu_oc::read_live_offsets_khz()?.adapter,
        };
        let desired = requested_khz.map(|khz| gpu_oc::LiveOffsets { adapter, khz });
        self.update(
            |j| &mut j.gpu,
            desired,
            || {
                gpu_oc::read_live_offsets_khz()
                    .ok()
                    .filter(|v| v.adapter == adapter)
            },
            |old, next| gpu_oc::apply_verified_offsets_khz(*old, *next),
            |_, _| None,
        )?;
        if self.legacy_gpu_unknown {
            // No legacy baseline can be inferred. Only a later game with a
            // verified live adapter and a fresh target can start a new transaction.
            self.legacy_gpu_unknown = false;
            self.save()?;
        }
        Ok(())
    }

    pub(super) fn relinquish_performance(&mut self) -> Result<(), String> {
        self.performance.relinquish();
        self.hunter.relinquish();
        self.save()
    }

    pub(super) fn relinquish_refresh(&mut self) -> Result<(), String> {
        self.refresh.relinquish();
        self.save()
    }

    pub(super) fn sync(
        &mut self,
        profile: Option<(&OptimizationProfile, &AppProfileRule)>,
    ) -> Option<String> {
        let mut failures = Vec::new();
        let mut record = |name: &str, result: Result<(), String>| {
            if let Err(e) = result {
                logger::warn(&format!("Game Mode {name}: {e}"));
                failures.push(format!("{name}: {e}"));
            }
        };
        if let Some((prof, rule)) = profile {
            let mode = prof.perf_mode.as_deref();
            record("performance", self.sync_performance(mode, prof.hunter_gear));
            let wants_plan = prof.ac_perf_plan;
            let plugged = power_tuning::confirmed_power_source();
            let enable_scheme = wants_plan && plugged == Some(true);
            let disable_scheme =
                (!wants_plan || plugged == Some(false)) && self.scheme.change.is_some();
            if disable_scheme && !enable_scheme {
                // Restore turbo indices before changing the Windows power overlay mode.
                record("turbo", self.sync_turbo(None));
                record("power plan", self.sync_scheme(false));
                record("turbo", self.sync_turbo(prof.turbo_mode.as_deref()));
            } else {
                if !wants_plan || plugged.is_some() {
                    record("power plan", self.sync_scheme(enable_scheme));
                }
                record("turbo", self.sync_turbo(prof.turbo_mode.as_deref()));
            }
            record("NVIDIA power", self.sync_nv_power(prof.nv_max_perf));
            record("GPU OC", self.sync_gpu(true));
            record(
                "refresh rate",
                self.sync_refresh(prof.auto_high_hz, rule.refresh_hz),
            );
            if self.color.change.is_some() {
                record("color", self.sync_color(None));
            }
        } else {
            run_exit_order(
                |step| match step {
                    // Restore turbo indices on the game power scheme before switching schemes away.
                    ExitStep::Turbo => ("turbo", self.sync_turbo(None)),
                    ExitStep::Scheme => ("power plan", self.sync_scheme(false)),
                    ExitStep::Gpu => ("GPU OC", self.sync_gpu(false)),
                    ExitStep::NvPower => ("NVIDIA power", self.sync_nv_power(false)),
                    ExitStep::Refresh => ("refresh rate", self.sync_refresh(false, None)),
                    ExitStep::Color => (
                        "color",
                        if self.color.change.is_some() {
                            self.sync_color(None)
                        } else {
                            Ok(())
                        },
                    ),
                    ExitStep::Performance => {
                        let was_owned_boost = self.performance.change.as_ref().is_some_and(|c| {
                            (matches!(c.applied.as_str(), "Hunter" | "Performance")
                                && c.before != c.applied)
                                || c.writing.as_deref().is_some_and(|w| {
                                    matches!(w, "Hunter" | "Performance") && w != c.before
                                })
                        });
                        let res = self.sync_performance(None, None);
                        let restored = res.is_ok()
                            && self.performance.change.is_none()
                            && !self.performance.manual;
                        if was_owned_boost && restored && win32::is_elevated() {
                            crate::features::cooling::apply_startup();
                        }
                        ("performance", res)
                    }
                },
                &mut record,
            );
        }
        (!failures.is_empty()).then(|| failures.join(" / "))
    }

    pub(super) fn finish(&mut self) -> Result<(), String> {
        let failed = self.sync(None);
        // Failed fields retain their original/target pairs. Manual flags only
        // expire on an actual session end, not on a HUD-only interlude.
        self.game_pid = 0;
        self.game_created = None;
        self.game_exe.clear();
        self.performance.manual = false;
        self.hunter.manual = false;
        self.refresh.manual = false;
        self.color.manual = false;
        self.scheme.manual = false;
        self.turbo.manual = false;
        self.nv_power.manual = false;
        self.gpu.manual = false;
        self.save()?;
        failed.map_or(Ok(()), Err)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExitStep {
    Turbo,
    Scheme,
    Gpu,
    NvPower,
    Refresh,
    Color,
    Performance,
}

const EXIT_ORDER: [ExitStep; 7] = [
    ExitStep::Turbo,
    ExitStep::Scheme,
    ExitStep::Gpu,
    ExitStep::NvPower,
    ExitStep::Refresh,
    ExitStep::Color,
    ExitStep::Performance,
];

fn run_exit_order(
    mut step_fn: impl FnMut(ExitStep) -> (&'static str, Result<(), String>),
    mut record: impl FnMut(&str, Result<(), String>),
) {
    for step in EXIT_ORDER {
        let (name, res) = step_fn(step);
        record(name, res);
    }
}

#[cfg(test)]
mod tests;
