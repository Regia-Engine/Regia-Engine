// SPDX-License-Identifier: MPL-2.0
//! Re-simulate from a checkpoint without allocating in the comparison loop.

use regia_detsim::hash::{self, Divergence, Mix, RING_TICKS, SystemFold, SystemRing, Systems};
use regia_detsim::replay::{self, DetInputSim, InputLog, Resim, TickInputs};
use regia_detsim::state::{self, DetReader, DetState, DetStateError, DetWriter};

#[derive(Default)]
struct Pair {
    distance: f32,
    points: u64,
}

impl DetState for Pair {
    const STATE_TAG: [u8; 8] = *b"pairtest";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.f32(self.distance);
        w.u64(self.points);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            distance: r.f32()?,
            points: r.u64()?,
        })
    }
}

impl SystemFold<2> for Pair {
    const SYSTEMS: Systems<2> = Systems::new(["movement", "score"]);

    fn fold_systems(&self, mix: &mut [Mix; 2]) {
        mix[0].f32(self.distance);
        mix[1].u64(self.points);
    }

    fn inject(&mut self, system: usize) -> bool {
        match system {
            0 => self.distance = f32::from_bits(self.distance.to_bits() ^ 1),
            1 => self.points ^= 1,
            _ => return false,
        }
        true
    }
}

impl DetInputSim<2> for Pair {
    type Input = u8;

    fn step(&mut self, tick: u64, inputs: &TickInputs<u8>) {
        let n = inputs.get(0).copied().unwrap_or_default();
        self.distance += f32::from(n) * 0.01;
        self.points = self.points.wrapping_add(tick ^ u64::from(n));
    }
}

fn step(sim: &mut Pair, inputs: &TickInputs<u8>) {
    sim.step(inputs.tick(), inputs);
}

fn record(start: u64, count: u64, checkpoint: u64) -> (InputLog<u8>, Vec<u8>, SystemRing<2>) {
    let mut pair = Pair::default();
    let mut log = InputLog::for_sim::<Pair, 2>(start);
    let mut ring = SystemRing::new();
    let mut snapshot = Vec::new();
    for tick in start..start + count {
        if tick == checkpoint {
            snapshot = state::snapshot(&pair, tick).expect("snapshot");
        }
        let inputs = TickInputs::from_sorted(tick, [(0, Some((tick % 13) as u8))]).expect("inputs");
        replay::step_recorded(&mut pair, inputs, &mut log, true).expect("record");
        ring.record(tick, &pair);
    }
    (log, snapshot, ring)
}

#[test]
fn resim_names_the_first_injected_system_and_stops_there() {
    let (mut log, snapshot, ring) = record(500, 200, 517);
    for tick in 517..700 {
        log.entry_mut(tick).expect("entry").hash = Default::default();
    }
    let mut calls = 0;
    let report = Resim { window_ticks: 180 }
        .run(&snapshot, &log, Some(&ring), |sim: &mut Pair, inputs| {
            calls += 1;
            step(sim, inputs);
            if inputs.tick() == 649 {
                assert!(hash::inject_divergence(sim, "score"));
            }
        })
        .expect("resim");
    assert_eq!((report.start_tick, report.ticks_run, calls), (517, 133, 133));
    assert_eq!(
        report.systems,
        [Divergence {
            system: "score",
            first_tick: 649
        }]
    );
    assert!(
        report
            .desync_report
            .as_deref()
            .expect("details")
            .contains("desync tick 649 first score")
    );
}

#[test]
fn resim_compares_all_ten_thousand_ticks_without_allocating() {
    let (log, snapshot, _) = record(0, 10_000, 0);
    let resim = Resim { window_ticks: 10_000 };
    let (count, result) = super::allocations(|| resim.run(&snapshot, &log, None, step));
    let report = result.expect("resim");
    assert!(report.systems.is_empty());
    assert!(report.desync_report.is_none());
    assert_eq!(report.ticks_run, 10_000);
    assert_eq!(count, 0);
}

#[test]
fn resim_restores_the_same_ring_twice_after_wrap() {
    let start = 1_000;
    let kept = RING_TICKS as u64;
    let (log, snapshot, original) = record(900, 100 + kept, start);
    let rerun = || {
        let mut rows = SystemRing::new();
        let (count, result) = super::allocations(|| {
            Resim { window_ticks: kept }.run(&snapshot, &log, Some(&original), |sim: &mut Pair, inputs| {
                step(sim, inputs);
                rows.record(inputs.tick(), sim);
            })
        });
        let report = result.expect("resim");
        assert!(report.systems.is_empty());
        assert_eq!(report.ticks_run, kept);
        assert_eq!(count, 0);
        state::to_bytes(&rows).expect("ring bytes")
    };
    let first = rerun();
    assert_eq!(first, state::to_bytes(&original).expect("recorded bytes"));
    assert_eq!(rerun(), first);
}

#[test]
fn resim_caps_the_callback_and_rejects_missing_evidence() {
    let (mut log, snapshot, ring) = record(10, 4, 10);
    let resim = Resim { window_ticks: 2 };
    let mut calls = 0;
    let report = resim
        .run(&snapshot, &log, Some(&ring), |sim: &mut Pair, inputs| {
            calls += 1;
            step(sim, inputs);
        })
        .expect("resim");
    assert_eq!((report.ticks_run, calls), (2, 2));

    let empty = SystemRing::new();
    assert_eq!(
        resim
            .run(&snapshot, &log, Some(&empty), step)
            .expect_err("missing ring")
            .code(),
        "missing_hashes"
    );
    log.entry_mut(11).expect("entry").hash.systems = None;
    assert_eq!(
        resim
            .run(&snapshot, &log, None, step)
            .expect_err("missing log")
            .code(),
        "missing_hashes"
    );
}

#[test]
fn resim_rejects_partial_evicted_and_mislabeled_rows_before_stepping_them() {
    let (mut log, snapshot, ring) = record(20, RING_TICKS as u64 + 1, 20);
    let resim = Resim { window_ticks: 2 };
    let never = |_: &mut Pair, _: &TickInputs<u8>| panic!("unverifiable step");
    assert_eq!(
        resim
            .run(&snapshot, &log, Some(&ring), never)
            .expect_err("evicted")
            .code(),
        "missing_hashes"
    );
    let mut partial = SystemRing::new();
    let mut row = hash::RingRow::new(20, Default::default());
    row.partial = true;
    partial.push_row(row);
    assert_eq!(
        resim
            .run(&snapshot, &log, Some(&partial), never)
            .expect_err("partial")
            .code(),
        "partial_hashes"
    );

    let expired = state::snapshot(&Pair::default(), 19).expect("snapshot");
    assert_eq!(
        resim.run(&expired, &log, None, never).expect_err("old").code(),
        "bad_window"
    );
    let end = state::snapshot(&Pair::default(), log.end_tick()).expect("snapshot");
    assert_eq!(
        resim.run(&end, &log, None, never).expect_err("past end").code(),
        "bad_window"
    );
    assert_eq!(
        Resim { window_ticks: 0 }
            .run(&snapshot, &log, None, never)
            .expect_err("empty")
            .code(),
        "bad_window"
    );

    log.entry_mut(20).expect("entry").hash.systems = Some(vec![0]);
    assert_eq!(
        resim.run(&snapshot, &log, None, never).expect_err("count").code(),
        "system_count"
    );
    log.entry_mut(20).expect("entry").inputs = TickInputs::new(22);
    assert_eq!(
        resim.run(&snapshot, &log, None, never).expect_err("gap").code(),
        "tick_gap"
    );
}

#[test]
fn resim_ties_use_system_order_and_the_window_never_wraps() {
    let (log, snapshot, ring) = record(u64::MAX - 5, 5, u64::MAX - 1);
    let report = Resim {
        window_ticks: u64::MAX,
    }
    .run(&snapshot, &log, Some(&ring), |sim: &mut Pair, inputs| {
        step(sim, inputs);
        assert!(hash::inject_divergence(sim, "score"));
        assert!(hash::inject_divergence(sim, "movement"));
    })
    .expect("resim");
    assert_eq!(report.ticks_run, 1);
    assert_eq!(
        report.systems,
        [
            Divergence {
                system: "movement",
                first_tick: u64::MAX - 1
            },
            Divergence {
                system: "score",
                first_tick: u64::MAX - 1
            },
        ]
    );
}

/// Re-run the committed arena trace through the callback. The log samples every twentieth
/// hash, so record the full comparisons from the live path and check all 600 against the pin.
#[test]
fn resim_matches_the_strict_arena_golden() {
    use regia_detsim::arena::{ArenaOrder, ArenaScenario};
    use regia_detsim::golden::scenarios::{INPUT_LOG_ARENA, INPUT_LOG_ARENA_LOG};
    use regia_detsim::golden::{self, DetRun, DetTrace, GoldenMode, StateHasher, TickRate};

    let fixture = InputLog::<ArenaOrder>::decode(INPUT_LOG_ARENA_LOG).expect("fixture");
    let snapshot = fixture.start_snapshot().expect("carried snapshot");
    let (start, mut live) = state::restore::<ArenaScenario>(snapshot).expect("arena");
    let mut log = InputLog::for_sim::<ArenaScenario, 3>(start);
    for entry in fixture.entries() {
        let row = replay::step_recorded(&mut live, entry.inputs.clone(), &mut log, true).expect("step");
        if let Some(words) = &entry.hash.systems {
            assert_eq!(words.as_slice(), row.systems.words);
        }
    }
    let mut tick_hashes = Vec::with_capacity(log.len());
    let report = Resim { window_ticks: 600 }
        .run(snapshot, &log, None, |sim: &mut ArenaScenario, inputs| {
            let row = replay::advance(sim, inputs);
            let mut hasher = StateHasher::new();
            hasher.u64("world", row.world);
            for (name, word) in ArenaScenario::SYSTEMS.names().iter().zip(row.systems.words) {
                hasher.u64(name, word);
            }
            tick_hashes.push(hasher.finish());
        })
        .expect("resim");
    assert_eq!(report.ticks_run, 600);
    assert!(report.systems.is_empty());
    let trace = DetTrace {
        scenario: INPUT_LOG_ARENA.to_owned(),
        run: DetRun::new(0, 600, TickRate::DEFAULT),
        tick_hashes,
        planted: false,
    };
    let path = golden::golden_path(&golden::engine_golden_dir(), INPUT_LOG_ARENA);
    let checked = golden::check_trace(&trace, &path, &golden::current_target(), GoldenMode::Check);
    println!("{}{}", golden::REPORT_PREFIX, checked.to_json());
    assert!(checked.passed(), "{checked}");
}

#[test]
fn resim_guards_the_step_and_restores_the_callers_float_mode() {
    use regia_detsim::fpu;

    let (log, snapshot, ring) = record(10, 2, 10);
    let resim = Resim { window_ticks: 2 };
    let before = fpu::set_flush_to_zero_for_tests();
    let expected = fpu::read_fp_env().flush_to_zero;
    let result = resim.run(&snapshot, &log, Some(&ring), |sim: &mut Pair, inputs| {
        assert!(fpu::read_fp_env().was_default());
        step(sim, inputs);
    });
    let restored = fpu::read_fp_env().flush_to_zero;
    let error = resim.run(&snapshot, &log, Some(&SystemRing::new()), step);
    let restored_on_error = fpu::read_fp_env().flush_to_zero;
    fpu::restore_fp_env(&before);
    assert!(result.expect("clean").systems.is_empty());
    assert_eq!(error.expect_err("missing").code(), "missing_hashes");
    assert_eq!((restored, restored_on_error), (expected, expected));
}

#[test]
fn resim_saved_hook_validates_the_checkpoint_ring_and_read_limits() {
    use regia_detsim::replay::{DesyncReplay, ReplayHook};
    use regia_detsim::state::DetReadLimits;

    let (mut log, snapshot, ring) = record(10, 5, 12);
    let hook = ReplayHook::<Pair, 2>::new();
    let window = Resim { window_ticks: 5 };
    let encoded = state::to_bytes(&ring).expect("ring");
    let limits = DetReadLimits::DEFAULT;
    let saved = log.encode().expect("log");
    let err = hook
        .resim(window, None, &saved, None, limits)
        .expect_err("no checkpoint");
    assert_eq!(err.code(), "no_snapshot");
    let err = hook
        .resim(window, Some(&snapshot), &saved, Some(&encoded[..4]), limits)
        .expect_err("short ring");
    assert_eq!(err.code(), "truncated");
    let tiny = DetReadLimits {
        max_bytes: 8,
        ..limits
    };
    let err = hook
        .resim(window, Some(&snapshot), &saved, None, tiny)
        .expect_err("large log");
    assert_eq!(err.code(), "length_limit");

    let clean = hook
        .resim(window, Some(&snapshot), &saved, Some(&encoded), limits)
        .expect("clean");
    assert_eq!(
        (clean.start_tick, clean.ticks_run, clean.last_agreed),
        (12, 3, Some(14))
    );
    assert_eq!(clean.first_diverging_tick(), None);
    assert!(log.entry_mut(13).expect("tick").inputs.replace(0, Some(5)));
    let changed = log.encode().expect("changed input");
    let split = hook
        .resim(window, Some(&snapshot), &changed, Some(&encoded), limits)
        .expect("split");
    assert_eq!(split.first_diverging_tick(), Some(13));
    assert_eq!(split.last_agreed, Some(12));
    assert_eq!(split.systems[0].system, "movement");
}
