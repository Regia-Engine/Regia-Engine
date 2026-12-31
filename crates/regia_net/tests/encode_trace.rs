// SPDX-License-Identifier: MPL-2.0
//! The `encode_trace` example as a test: the trace format reads back what it writes, the synthetic
//! vehicle match has the shape it promises, every method measures through the real encoders, and
//! projectile spawn events cost less than replicating projectiles as entities.

#[allow(dead_code)]
#[path = "../examples/encode_trace.rs"]
mod encode_trace;

use encode_trace::{
    KIND_ROCKET, KIND_SHELL, Options, SyntheticConfig, TraceEvent, measure, parse_trace, run, synthesize,
    trace_shape, write_trace,
};
use glam::{Quat, Vec3};
use regia_net::replication::{NetTransform, TransformReplication, transform_record_bits};

/// A match small enough for a debug build: 40 vehicles, 3 clients, 3 s, a 60-shell burst and an
/// 8-vehicle wave.
fn small() -> SyntheticConfig {
    SyntheticConfig {
        seconds: 3.0,
        hz: 60,
        vehicles: 40,
        clients: 3,
        map_half_m: 300.0,
        shells_per_s: 20.0,
        rockets_per_s: 6.0,
        burst_at_s: 1.0,
        burst_shells: 60,
        wave_at_s: 2.0,
        wave_size: 8,
        seed: 7,
    }
}

fn mover(x: f32, speed: f32) -> NetTransform {
    NetTransform {
        translation: Vec3::new(x, 3.0, -40.0),
        rotation: Quat::from_rotation_y(0.7),
        scale: Vec3::ONE,
        velocity: Some(Vec3::new(speed, 0.0, 0.0)),
    }
}

#[test]
fn transform_record_bits_follow_the_record_forms() {
    let m = TransformReplication::Movement;
    let a = mover(10.0, 20.0);
    let abs = transform_record_bits(m, &a, None, Some(0.001));
    let raw_position = transform_record_bits(m, &a, None, None);
    assert!(
        abs > 0 && raw_position > abs,
        "grid {abs} bits, raw position {raw_position} bits"
    );

    // One tick later at 20 m/s: the delta against the previous state is smaller than the spawn form.
    let b = mover(10.0 + 20.0 / 60.0, 20.0);
    let delta = transform_record_bits(m, &b, Some((&a, 1)), Some(0.001));
    assert!(delta < abs, "delta {delta} bits, absolute {abs} bits");
    let same = transform_record_bits(m, &a, Some((&a, 1)), Some(0.001));
    assert!(same <= delta, "unchanged {same} bits, moved {delta} bits");

    // Past the velocity grid (±64 m/s) the velocity travels as raw f32.
    let fast = transform_record_bits(m, &mover(10.0, 140.0), None, Some(0.001));
    assert!(fast > abs, "140 m/s {fast} bits, 20 m/s {abs} bits");
    // A position-only record carries no rotation or velocity.
    assert!(transform_record_bits(TransformReplication::PositionOnly, &a, None, Some(0.001)) < abs);
}

#[test]
fn a_written_trace_reads_back_unchanged() {
    let trace = synthesize(&small());
    let text = write_trace(&trace);
    let back = parse_trace(&text).expect("the written trace parses");
    assert_eq!(back, trace);
}

#[test]
fn trace_errors_name_the_line() {
    let bad = [
        ("hz 60\n", 1),
        (
            "regia-trace 1\nhz 60\nkind 0 v\nview 0 1\ntick 0\ns 1 3 0 0 0 0 0 0 1 0 0 0\n",
            6,
        ),
        (
            "regia-trace 1\nhz 60\nkind 0 v\nview 0 1\ntick 0\nu 1 0 0 x 0 0 0 1 0 0 0\n",
            6,
        ),
        ("regia-trace 1\nhz 60\nkind 0 v\nview 0 1\ntick 2\ntick 1\n", 6),
        (
            "regia-trace 1\nhz 60\nkind 0 v\nview 0 1\ntick 0\nu 1 0 0 0 0 0 0 1 0 0 0 abc\n",
            6,
        ),
    ];
    for (text, line) in bad {
        let err = parse_trace(text).expect_err(text);
        assert_eq!(err.line, line, "{text:?}: {err}");
    }
    let no_view = parse_trace("regia-trace 1\nhz 60\nkind 0 v\n").expect_err("no view");
    assert_eq!(no_view.line, 0);
    let ok = parse_trace(
        "regia-trace 1 # header\nhz 30\nkind 4 crate world 2\nview 0 9\ntick 0\ns 9 4 1 2 3 0 0 0 1 0 0 0 0aff\ntick 3\nd 9\n",
    )
    .expect("a minimal trace parses");
    assert_eq!(ok.ticks.len(), 4);
    assert_eq!(ok.kinds.first().and_then(|k| k.radius_m), None);
    assert!(
        matches!(ok.ticks.first().and_then(|t| t.first()), Some(TraceEvent::Spawn { motion, .. }) if motion.opaque == [0x0a, 0xff])
    );
}

#[test]
fn the_vehicle_match_has_its_shape() {
    // The default report's length: the one-second burst is a small part of the mean live count, as in a match.
    let cfg = SyntheticConfig::vehicle_match(30.0, 3);
    let shape = trace_shape(&synthesize(&cfg));
    assert_eq!(shape.clients, 8);
    let kind = |name: &str| shape.kinds.iter().find(|k| k.name == name).expect(name);
    let vehicles = kind("hover-vehicle");
    assert_eq!(vehicles.max_live, 264, "200 at the start plus the wave of 64");
    assert_eq!(vehicles.most_in_tick, 200, "the start spawns 200 in one tick");
    assert!(vehicles.spawns == 264);
    let shells = kind("shell");
    assert!(
        shells.most_in_second >= 300,
        "the burst: {} shells in one second",
        shells.most_in_second
    );
    let rockets = kind("rocket");
    let live = shells.mean_live + rockets.mean_live;
    assert!(
        (60.0..160.0).contains(&live),
        "about 100 live projectiles, got {live:.1}"
    );
}

#[test]
fn spawn_events_cost_less_than_projectile_entities() {
    let trace = synthesize(&small());
    let opts = Options::default();
    let entities = measure(&trace, &opts, &[], true).expect("entity mode measures");
    let events = measure(&trace, &opts, &[KIND_SHELL, KIND_ROCKET], false).expect("event mode measures");
    assert_eq!(entities.rows.len(), 10, "five methods at two rates");
    assert_eq!(events.rows.len(), 10);
    assert!(
        events
            .event_sizes
            .is_some_and(|(fired, ended)| fired > ended && fired < 24.0)
    );

    let row = |mode: &encode_trace::ModeReport, method: &str, hz: u32| {
        mode.rows
            .iter()
            .find(|r| r.method.starts_with(method) && r.send_hz == hz)
            .cloned()
            .expect(method)
    };
    for hz in [20, 30] {
        let raw = row(&entities, "raw f32", hz);
        let abs = row(&entities, "transform record, absolute", hz);
        let open = row(&entities, "external, acked deltas", hz);
        let held = row(&entities, "external, budget", hz);
        assert!(abs.per_second.mean < raw.per_second.mean, "{abs:?} vs {raw:?}");
        assert!(open.per_second.mean < raw.per_second.mean, "{open:?} vs {raw:?}");
        assert_eq!(raw.events.mean, 0.0);
        // The budget caps every one-second window near 32 KiB (the carry lets one send run over).
        assert!(held.per_second.max <= 32.0 * 1024.0 * 1.1, "{held:?}");
        assert!(held.deferred.is_some() && held.ages.is_some());

        let ev_abs = row(&events, "transform record, absolute", hz);
        let ev_open = row(&events, "external, acked deltas", hz);
        assert!(ev_abs.events.mean > 0.0, "events were sent: {ev_abs:?}");
        assert!(
            ev_abs.per_second.mean + ev_abs.events.mean < abs.per_second.mean,
            "events {ev_abs:?} vs entities {abs:?}"
        );
        assert!(
            ev_open.per_second.mean + ev_open.events.mean < open.per_second.mean,
            "events {ev_open:?} vs entities {open:?}"
        );
    }
    // The burst table exists in event mode only: no budget, events not charged, events charged.
    assert!(entities.burst.is_empty());
    assert_eq!(events.burst.len(), 6, "three rows at two rates");
    let rate = f64::from(opts.burst_kib) * 1024.0;
    for hz in [20, 30] {
        let rows: Vec<_> = events.burst.iter().filter(|r| r.send_hz == hz).collect();
        let [open, plain, charged] = rows.as_slice() else {
            panic!("{hz} Hz: {rows:?}");
        };
        assert!(open.deferred.is_none() && open.age.is_none() && open.charged == (0, 0));
        assert!(plain.method.ends_with("not charged") && plain.charged == (0, 0));
        assert!(charged.method.ends_with("events charged"), "{charged:?}");
        assert!(charged.charged.0 > 0, "events were charged: {charged:?}");
        assert!(plain.deferred.is_some() && charged.age.is_some());
        // Charging holds state plus events near the configured rate (one send may run over by
        // its carry); the uncharged run counts only the state packets against it.
        assert!(charged.link.2 <= rate * 1.1, "{charged:?}");
        assert!(charged.delta_max > 0.0 && charged.delta_p99 <= charged.delta_max);
        assert!(charged.deferred >= plain.deferred, "{plain:?} vs {charged:?}");
    }
    // Every replicated kind has a bytes-per-record row for every method.
    for kind in ["hover-vehicle", "shell", "rocket"] {
        let n = entities.kinds.iter().filter(|k| k.kind == kind).count();
        assert_eq!(n, 8, "{kind}: 4 methods at 2 rates");
    }
}

#[test]
fn the_command_line_measures_a_trace_file() {
    let dir = regia_test_utils::unique_temp_dir("encode-trace");
    let trace_path = dir.join("small.trace");
    let report_path = dir.join("report.md");
    std::fs::write(&trace_path, write_trace(&synthesize(&small()))).expect("write the trace");
    let args: Vec<String> = [
        "--trace",
        trace_path.to_str().expect("utf-8 temp path"),
        "--send-hz",
        "30",
        "--rtt-ms",
        "50",
        "--event-kinds",
        "1,2",
        "--loss",
        "0.05",
        "--out",
        report_path.to_str().expect("utf-8 temp path"),
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let report = run(&args).expect("the tool runs");
    assert!(
        report.contains("## every kind replicated as entities"),
        "{report}"
    );
    assert!(
        report.contains("## shell, rocket sent once as spawn events"),
        "{report}"
    );
    assert!(report.contains("| far |"), "{report}");
    assert!(report.contains("### Burst"), "{report}");
    assert_eq!(
        std::fs::read_to_string(&report_path).expect("report written"),
        report
    );

    assert!(
        run(&["--send-hz".into(), "7".into()]).is_err(),
        "7 Hz does not divide 60 Hz"
    );
    assert!(run(&["--bogus".into()]).is_err());
    assert!(run(&["--help".into()]).is_ok_and(|h| h.contains("usage")));
    let _ = std::fs::remove_dir_all(&dir);
}
