use super::*;
use std::cell::{Cell, RefCell};

fn sync<T: Copy + Eq + std::fmt::Debug>(
    field: &mut Field<T>,
    hardware: &Cell<T>,
    desired: Option<T>,
) -> Vec<Field<T>> {
    let mut records = Vec::new();
    field
        .reconcile(
            desired,
            || Some(hardware.get()),
            |expected, value| {
                assert_eq!(hardware.get(), *expected);
                hardware.set(*value);
                Ok(())
            },
            |_, _| Vec::new(),
            |state| {
                records.push(state.clone());
                Ok(())
            },
        )
        .unwrap();
    records
}

#[test]
fn game_a_manual_change_then_game_b() {
    let hz = Cell::new(60u32);
    let mut field = Field::default();
    let saved = sync(&mut field, &hz, Some(165));
    assert_eq!(saved.len(), 2);
    assert_eq!(saved[0].change.as_ref().unwrap().writing, Some(165));
    assert_eq!(saved[1].confirmed(), Some(&165));
    hz.set(120);
    sync(&mut field, &hz, Some(240));
    assert!(field.manual && field.change.is_none());
    for desired in [Some(165), None, Some(144), None] {
        // A config sync, HUD-only interlude, another game and exit.
        assert!(sync(&mut field, &hz, desired).is_empty());
        assert_eq!(hz.get(), 120);
    }
}

#[test]
fn game_b_first_override_captures_current() {
    let hz = Cell::new(60u32);
    let mut field = Field::default();
    assert!(sync(&mut field, &hz, None).is_empty());
    hz.set(120);
    sync(&mut field, &hz, Some(165));
    assert_eq!(field.change.as_ref().unwrap().before, 120);
    sync(&mut field, &hz, Some(240));
    sync(&mut field, &hz, None);
    assert_eq!(hz.get(), 120);
    assert_eq!(field, Field::default());
}

#[test]
fn matching_initial_value_is_still_guarded_on_config_update() {
    let hz = Cell::new(165u32);
    let mut field = Field::default();
    sync(&mut field, &hz, Some(165));
    hz.set(120);
    sync(&mut field, &hz, Some(240));
    assert_eq!(hz.get(), 120);
    assert!(field.manual);
}

#[test]
fn gpu_manual_change_survives_exit() {
    let clocks = Cell::new((-10_500i32, 45_000i32));
    let mut field = Field::default();
    sync(&mut field, &clocks, Some((120_000, 300_000)));
    clocks.set((120_000, 333_000));
    sync(&mut field, &clocks, None);
    assert_eq!(clocks.get(), (120_000, 333_000));
    assert!(field.manual);
    let mut next = Field::default();
    sync(&mut next, &clocks, Some((100_000, 200_000)));
    sync(&mut next, &clocks, None);
    assert_eq!(clocks.get(), (120_000, 333_000));
}

#[test]
fn no_hardware_write_without_both_live_read_and_write_ahead_record() {
    let mut field = Field::default();
    assert!(field
        .reconcile(
            Some(165u32),
            || None,
            |_, _| panic!(),
            |_, _| Vec::new(),
            |_| panic!()
        )
        .is_err());
    assert_eq!(field, Field::default());
    assert!(field
        .reconcile(
            Some(165),
            || Some(60),
            |_, _| panic!(),
            |_, _| Vec::new(),
            |_| Err("storage unavailable".into())
        )
        .is_err());
    let mut applied = Field::owned(60u32, 165);
    let old = applied.clone();
    assert!(applied
        .reconcile(
            None,
            || None,
            |_, _| panic!(),
            |_, _| Vec::new(),
            |_| panic!()
        )
        .is_err());
    assert_eq!(applied, old);
}

#[test]
fn interrupted_write_can_be_recovered_without_discarding_other_items() {
    let mut j = RecoveryJournal {
        version: VERSION,
        ..Default::default()
    };
    let mut refresh = Field::default();
    let hz = Cell::new(60u32);
    let result = refresh.reconcile(
        Some(165),
        || Some(hz.get()),
        |_, new| {
            hz.set(*new);
            Err("WMI outcome unknown".into())
        },
        |_, _| Vec::new(),
        |state| {
            j.refresh = state.clone();
            Ok(())
        },
    );
    assert!(result.is_err());
    let gpu = |khz| gpu_oc::LiveOffsets {
        adapter: [1, 2, 3, 4],
        khz,
    };
    j.gpu = Field::owned(gpu((10_000, 33_000)), gpu((90_000, 66_000)));
    let mut restored = RecoveryJournal::decode(&serde_json::to_string(&j).unwrap()).unwrap();
    sync(&mut restored.refresh, &hz, None);
    assert_eq!(hz.get(), 60);
    assert!(restored.refresh.change.is_none());
    assert!(restored
        .gpu
        .reconcile(
            None,
            || None,
            |_, _| panic!(),
            |_, _| Vec::new(),
            |_| panic!()
        )
        .is_err());
    assert!(restored.has_recoverable_override());
    assert_eq!(restored.gpu, j.gpu);
}

#[test]
fn turbo_scheme_and_power_source_switch() {
    let key = |guid: &str, plugged_in| TurboTarget {
        scheme_guid: guid.into(),
        plugged_in,
    };
    let a_ac = key("a", true);
    let a_dc = key("a", false);
    let b_dc = key("b", false);
    let baseline = [
        TurboValues::new(3, 0, None),
        TurboValues::new(1, 3479, None),
        TurboValues::new(5, 3917, None),
    ];
    let hardware = Cell::new(baseline);
    let index = |k: &TurboTarget| {
        if k == &a_ac {
            0
        } else if k == &a_dc {
            1
        } else {
            assert_eq!(k, &b_dc);
            2
        }
    };
    let calls = RefCell::new(Vec::new());
    let read = |k: &TurboTarget| Some(hardware.get()[index(k)]);
    let write = |k: &TurboTarget, old, new| {
        let mut values = hardware.get();
        assert_eq!(values[index(k)], old);
        values[index(k)] = new;
        hardware.set(values);
        calls.borrow_mut().push((index(k), new));
        Ok(())
    };
    let mut j = RecoveryJournal::default();
    let gaming = TurboValues::new(2, 4100, None);
    for k in [&a_ac, &a_dc, &b_dc] {
        j.sync_turbo_with(Some((k.clone(), gaming)), read, write, |_| Ok(()))
            .unwrap();
        assert!(j.has_recoverable_override()); // turbo alone
        assert_eq!(j.turbo_target.as_ref(), Some(k));
        assert_eq!(j.turbo.change.as_ref().unwrap().before, baseline[index(k)]);
    }
    j.sync_turbo_with(None, read, write, |_| Ok(())).unwrap();
    assert_eq!(hardware.get(), baseline);
    assert_eq!(
        *calls.borrow(),
        vec![
            (0, gaming),
            (0, baseline[0]),
            (1, gaming),
            (1, baseline[1]),
            (2, gaming),
            (2, baseline[2])
        ]
    );
    assert!(!j.has_recoverable_override());
}

#[test]
fn turbo_unreadable_original_blocks_new_target_and_manual_change_is_sticky() {
    let a = TurboTarget {
        scheme_guid: "a".into(),
        plugged_in: true,
    };
    let b = TurboTarget {
        scheme_guid: "b".into(),
        plugged_in: false,
    };
    let mut j = RecoveryJournal {
        turbo_target: Some(a.clone()),
        turbo: Field::owned(
            TurboValues::new(3, 0, None),
            TurboValues::new(2, 4100, None),
        ),
        ..Default::default()
    };
    let desired = Some((b, TurboValues::new(4, 0, None)));
    assert!(j
        .sync_turbo_with(desired.clone(), |_| None, |_, _, _| panic!(), |_| panic!())
        .is_err());
    assert_eq!(j.turbo_target, Some(a));
    j.sync_turbo_with(
        desired,
        |_| Some(TurboValues::new(2, 4123, None)),
        |_, _, _| panic!(),
        |_| Ok(()),
    )
    .unwrap();
    assert!(j.turbo.manual && j.turbo_target.is_none());
}

#[test]
fn turbo_interrupted_after_freq0_roundtrips_and_restores_without_relinquishing() {
    let key = TurboTarget {
        scheme_guid: "s".into(),
        plugged_in: true,
    };
    let before = TurboValues::new(3, 3843, Some(2800));
    let target = TurboValues::new(2, 4100, Some(3100));
    let after_boost = TurboValues::partial_after_boost(before, target);
    let after_freq0 = TurboValues::partial_after_freq0(before, target);
    let hardware = Cell::new(before);
    let saved = RefCell::new(String::new());
    let mut j = RecoveryJournal {
        version: VERSION,
        ..Default::default()
    };

    let res = j.sync_turbo_with(
        Some((key.clone(), target)),
        |_| Some(hardware.get()),
        |_, _, _| {
            hardware.set(after_freq0);
            Err("interrupted after freq0".into())
        },
        |next| {
            *saved.borrow_mut() = serde_json::to_string(next).unwrap();
            Ok(())
        },
    );
    assert!(res.is_err());

    let mut restored = RecoveryJournal::decode(&saved.borrow()).unwrap();
    let change = restored.turbo.change.as_ref().unwrap();
    assert_eq!(change.partial, Some(after_boost));
    assert_eq!(change.extra_partials, vec![after_freq0]);

    restored
        .sync_turbo_with(
            None,
            |_| Some(hardware.get()),
            |k, old, new| {
                assert_eq!(k, &key);
                assert_eq!(old, after_freq0);
                hardware.set(new);
                Ok(())
            },
            |_| Ok(()),
        )
        .unwrap();
    assert!(!restored.turbo.manual);
    assert!(restored.turbo.change.is_none());
    assert!(restored.turbo_target.is_none());
    assert_eq!(hardware.get(), before);
}

#[test]
fn turbo_values_decode_legacy_pair_and_roundtrip_hybrid() {
    let legacy_pair: TurboValues = serde_json::from_str("[3, 3843]").unwrap();
    assert_eq!(legacy_pair, TurboValues::new(3, 3843, None));

    let hybrid = TurboValues::new(3, 3843, Some(2800));
    let mut j = RecoveryJournal {
        version: VERSION,
        turbo_target: Some(TurboTarget {
            scheme_guid: "s".into(),
            plugged_in: true,
        }),
        turbo: Field::owned(hybrid, TurboValues::new(2, 4100, Some(3100))),
        ..Default::default()
    };
    let raw = serde_json::to_string(&j).unwrap();
    let decoded = RecoveryJournal::decode(&raw).unwrap();
    assert_eq!(decoded.turbo, j.turbo);

    let legacy_json = raw
        .replace("[3,3843,2800]", "[3,3843]")
        .replace("[2,4100,3100]", "[2,4100]");
    let legacy_decoded = RecoveryJournal::decode(&legacy_json).unwrap();
    assert_eq!(
        legacy_decoded.turbo,
        Field::owned(
            TurboValues::new(3, 3843, None),
            TurboValues::new(2, 4100, None)
        )
    );

    j.performance = Field::owned("Smart".into(), "Hunter".into());
    j.refresh = Field::owned(60, 165);
    assert!(j.has_pending_fields());
}

#[test]
fn exit_order_restores_turbo_before_scheme_and_performance_last() {
    let mut order = Vec::new();
    run_exit_order(
        |step| {
            order.push(step);
            ("step", Ok(()))
        },
        |_, _| {},
    );
    let turbo_idx = order.iter().position(|&s| s == ExitStep::Turbo).unwrap();
    let scheme_idx = order.iter().position(|&s| s == ExitStep::Scheme).unwrap();
    assert!(turbo_idx < scheme_idx);
    assert_eq!(order, EXIT_ORDER);
}

#[test]
fn recovery_while_game_still_alive() {
    let old = RecoveryJournal {
        version: VERSION,
        game_pid: 80,
        game_exe: "a.exe".into(),
        game_created: Some(42),
        tray_pid: 27,
        generation: 11,
        refresh: Field::owned(120, 165),
        color: Field::owned(
            ColorPreference { value: None },
            ColorPreference { value: Some(1) },
        ),
        turbo_target: Some(TurboTarget {
            scheme_guid: "a".into(),
            plugged_in: false,
        }),
        turbo: Field::owned(
            TurboValues::new(3, 3843, None),
            TurboValues::new(2, 4100, None),
        ),
        gpu: Field {
            change: None,
            manual: true,
        },
        ..Default::default()
    };
    let decoded = RecoveryJournal::decode(&serde_json::to_string(&old).unwrap()).unwrap();
    assert!(decoded.matches_process(true, Some(42)));
    assert!(decoded.matches_process(true, None));
    assert!(!decoded.matches_process(true, Some(43)));
    assert!(!decoded.matches_process(false, None));
    let mut adopted = decoded.rebound(80, "a.exe", 12, Some(42));
    assert!(RecoveryJournal::owner_matches(Some(&decoded), old.owner()));
    assert!(!RecoveryJournal::owner_matches(Some(&adopted), old.owner()));
    assert_eq!(adopted.turbo, old.turbo);
    assert_eq!(adopted.color, old.color);
    assert!(adopted.gpu.manual);
    let hz = Cell::new(165);
    sync(&mut adopted.refresh, &hz, Some(240));
    sync(&mut adopted.refresh, &hz, None);
    assert_eq!(hz.get(), 120);
}

#[test]
fn recovery_journal_roundtrips_json() {
    let old = r#"{"trayPid":42,"gamePid":88,"gpuOcApplied":true,"preHunterGear":4,
        "prevNvPowerMode":"optimal","prevPowerSchemeGuid":"381b4222-f694-41f0-9685-ff5bb260df2e",
        "preRefreshHz":60,"appliedRefreshHz":165}"#;
    let mut migrated = RecoveryJournal::decode(old).unwrap();
    assert!(migrated.gpu.manual && migrated.legacy_gpu_unknown);
    assert!(migrated.nv_power.manual && migrated.nv_power.change.is_none());
    assert!(migrated.scheme.manual && migrated.scheme.change.is_none());
    assert!(migrated.hunter.change.is_none());
    assert_eq!(migrated.refresh, Field::owned(60, 165));
    migrated = migrated.rebound(88, "a.exe", 100, Some(8));
    let raw = serde_json::to_string(&migrated).unwrap();
    assert_eq!(RecoveryJournal::decode(&raw).unwrap(), migrated);
    migrated.version = VERSION + 1;
    assert!(RecoveryJournal::decode(&serde_json::to_string(&migrated).unwrap()).is_err());
}

#[test]
fn should_restore_setting_respects_user_modifications() {
    let mut perf = Field::owned("Smart", "Hunter");
    let mode = Cell::new("Performance");
    sync(&mut perf, &mode, None);
    assert!(perf.manual);
    assert_eq!(mode.get(), "Performance");
    let mut color = Field::owned(None, Some(2u32));
    let current = Cell::new(Some(2u32));
    sync(&mut color, &current, None);
    assert_eq!(current.get(), None);
}
