// SPDX-License-Identifier: MPL-2.0
//! End-to-end checks of the recording format, the tolerance spec and the comparison (ADR-14443).

#![allow(clippy::unwrap_used)]

use regia_feel::{
    AlignKind, Alignment, Channel, ChannelTolerance, FeelError, FeelTolerance, MetricKind, MetricSpec,
    Recorder, Recording, Unit, compare,
};

const HZ: f64 = 60.0;

/// A hover-acceleration run: speed rises as a first-order lag towards 20 m/s, yaw rate is a slow
/// sine, thrust is a held ramp. `delay` shifts every channel later by whole ticks (the first value
/// is held), `speed_scale` scales the speed channel.
fn run(build: &str, delay: usize, speed_scale: f64) -> Recording {
    let n: usize = 600;
    let speed = |i: usize| 1.0 + 19.0 * (1.0 - (-(i as f64 / HZ) / 0.8).exp());
    let yaw = |i: usize| 0.3 * (i as f64 / HZ * 1.7).sin();
    let thrust = |i: usize| 4000.0 + 10.0 * (i.min(240) as f64);
    let mut rec = Recorder::new(vec![
        Channel::new("speed", Unit::MetersPerSecond),
        Channel::new("yaw_rate", Unit::RadiansPerSecond),
        Channel::new("thrust", Unit::Newtons),
    ]);
    rec.meta("game", "partner-game").unwrap();
    rec.meta("scenario", "hover-accel").unwrap();
    rec.meta("build", build).unwrap();
    rec.meta("tick_hz", "60").unwrap();
    for i in 0..n {
        let src = i.saturating_sub(delay);
        rec.push(i as f64 / HZ, &[speed(src) * speed_scale, yaw(src), thrust(src)])
            .unwrap();
    }
    rec.finish().unwrap()
}

fn chan(abs: f64, rel: f64) -> ChannelTolerance {
    ChannelTolerance { abs, rel, rms: None }
}

fn metric(name: &str, kind: MetricKind, channel: &str, abs: f64, rel: f64) -> MetricSpec {
    MetricSpec {
        name: name.into(),
        kind,
        channel: channel.into(),
        abs,
        rel,
    }
}

/// A spec with a channel tolerance on every channel and one metric of every kind.
fn full_spec(alignment: Alignment) -> FeelTolerance {
    let mut tol = FeelTolerance::new(alignment);
    tol.channels.0.push(("speed".into(), chan(1e-9, 0.0)));
    tol.channels.0.push(("yaw_rate".into(), chan(1e-9, 0.0)));
    tol.channels.0.push(("thrust".into(), chan(1e-9, 0.0)));
    tol.metrics = vec![
        metric("top_speed", MetricKind::Peak, "speed", 0.0, 0.0),
        metric("min_yaw", MetricKind::Min, "yaw_rate", 0.0, 0.0),
        metric("end_speed", MetricKind::Final, "speed", 0.0, 0.0),
        metric(
            "reach_15",
            MetricKind::TimeToThreshold {
                threshold: 15.0,
                rising: true,
            },
            "speed",
            0.0,
            0.0,
        ),
        metric(
            "settle_20",
            MetricKind::SettleTime {
                band: 0.5,
                target: 20.0,
            },
            "speed",
            0.0,
            0.0,
        ),
        metric(
            "speed_overshoot",
            MetricKind::Overshoot { target: 20.0 },
            "speed",
            0.0,
            0.0,
        ),
        metric("impulse", MetricKind::Integral, "thrust", 0.0, 0.0),
        metric(
            "cruise",
            MetricKind::MeanOver {
                from_s: 6.0,
                to_s: 9.0,
            },
            "speed",
            0.0,
            0.0,
        ),
    ];
    tol
}

#[test]
fn identical_recordings_pass_with_zero_error() {
    let a = run("a1", 0, 1.0);
    let report = compare(&a, &a.clone(), &full_spec(Alignment::SameTicks)).unwrap();
    assert!(report.pass, "{}", report.to_text());
    assert_eq!(report.channels.len(), 3);
    for c in &report.channels {
        assert_eq!(c.max_abs_err, 0.0, "{}", c.name);
        assert_eq!(c.rms, 0.0, "{}", c.name);
        assert_eq!(c.first_sample_failure_t, None, "{}", c.name);
    }
    assert_eq!(report.metrics.len(), 8);
    for m in &report.metrics {
        assert!(m.before.is_some(), "{} has no value", m.name);
        assert_eq!(m.delta, Some(0.0), "{}", m.name);
        assert!(m.pass, "{}", m.name);
    }
    assert_eq!(report.first_failure_t, None);
    assert_eq!(report.alignment.kind, AlignKind::SameTicks);
    assert_eq!(report.alignment.samples, 600);
    // Channels and metrics come out sorted by name.
    let names: Vec<&str> = report.metrics.iter().map(|m| m.name.as_str()).collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    assert_eq!(names, sorted);
    assert_eq!(report.channels[0].name, "speed");
    assert!(report.to_text().starts_with("feel compare: PASS"));
}

#[test]
fn speed_scaled_by_five_percent_fails_exactly_the_tighter_metrics() {
    let before = run("a1", 0, 1.0);
    let after = run("b2", 0, 1.05);
    let mut tol = FeelTolerance::new(Alignment::SameTicks);
    // Channel tolerances loose enough that only metrics decide.
    tol.channels.0.push(("speed".into(), chan(10.0, 0.0)));
    tol.channels.0.push(("yaw_rate".into(), chan(0.0, 0.0)));
    tol.metrics = vec![
        // Scale-proportional metrics of the scaled channel: each moves by exactly 5 % of its value.
        metric("speed_peak_2pct", MetricKind::Peak, "speed", 0.0, 0.02),
        metric("speed_final_4pct", MetricKind::Final, "speed", 0.0, 0.04),
        metric("speed_min_4p9pct", MetricKind::Min, "speed", 0.0, 0.049),
        metric("speed_integral_6pct", MetricKind::Integral, "speed", 0.0, 0.06),
        metric(
            "speed_cruise_10pct",
            MetricKind::MeanOver {
                from_s: 2.0,
                to_s: 8.0,
            },
            "speed",
            0.0,
            0.10,
        ),
        metric("speed_peak_5p1pct", MetricKind::Peak, "speed", 0.0, 0.051),
        // The untouched channel passes at zero tolerance.
        metric("yaw_min_exact", MetricKind::Min, "yaw_rate", 0.0, 0.0),
        metric("yaw_peak_exact", MetricKind::Peak, "yaw_rate", 0.0, 0.0),
    ];
    let report = compare(&before, &after, &tol).unwrap();
    assert!(!report.pass);
    assert_eq!(
        report.failing_metrics(),
        vec!["speed_final_4pct", "speed_min_4p9pct", "speed_peak_2pct"]
    );
    assert!(report.failing_channels().is_empty());
    for m in &report.metrics {
        if let (Some(b), Some(d)) = (m.before, m.delta)
            && m.channel == "speed"
        {
            assert!((d / b - 0.05).abs() < 1e-12, "{}: {d} / {b}", m.name);
        }
    }
    // The text names every failing metric, ahead of every passing line.
    let text = report.to_text();
    let first_pass = text.find("PASS ").unwrap();
    for name in report.failing_metrics() {
        let at = text
            .find(&format!("FAIL metric {name} "))
            .unwrap_or_else(|| panic!("{name} missing:\n{text}"));
        assert!(at < first_pass, "{name} after a PASS line:\n{text}");
    }
    // The JSON names them too.
    let json = report.to_json();
    for name in report.failing_metrics() {
        assert!(json.contains(&format!("\"name\": \"{name}\"")));
    }
}

#[test]
fn run_delayed_three_ticks_passes_under_lag_search_and_fails_under_same_ticks() {
    let before = run("a1", 0, 1.0);
    let after = run("b2", 3, 1.0);
    // 0.1 s is 6 ticks at 60 Hz.
    let lagged = full_spec(Alignment::LagSearch { max_lag_s: 0.1 });
    let report = compare(&before, &after, &lagged).unwrap();
    assert!(report.pass, "{}", report.to_text());
    assert_eq!(report.alignment.kind, AlignKind::LagSearch);
    assert_eq!(report.alignment.lag_ticks, 3);
    assert_eq!(report.alignment.lag_s, 3.0 / HZ);
    assert_eq!(report.alignment.samples, 597);
    assert!(report.to_text().contains("lag 3 ticks"));
    assert!(report.to_json().contains("\"lag_ticks\": 3,"));
    for c in &report.channels {
        assert_eq!(c.max_abs_err, 0.0, "{}", c.name);
    }

    let report = compare(&before, &after, &full_spec(Alignment::SameTicks)).unwrap();
    assert!(!report.pass);
    assert_eq!(report.alignment.lag_ticks, 0);
    // Every channel moves from the first changing tick on.
    assert_eq!(report.failing_channels(), vec!["speed", "thrust", "yaw_rate"]);
    assert_eq!(report.first_failure_t, Some(1.0 / HZ));

    // The other way round: the before run is the late one.
    let report = compare(&after, &before, &lagged).unwrap();
    assert_eq!(report.alignment.lag_ticks, -3);
    assert!(report.pass, "{}", report.to_text());
}

/// A small run with values exact in binary, so the pinned JSON below is the same on every target.
fn small(build: &str, speed: [f64; 5]) -> Recording {
    let mut rec = Recorder::new(vec![
        Channel::new("speed", Unit::MetersPerSecond),
        Channel::new("slip", Unit::Radians),
    ]);
    rec.meta("game", "partner-game").unwrap();
    rec.meta("scenario", "car-skidpad").unwrap();
    rec.meta("build", build).unwrap();
    rec.meta("tick_hz", "4").unwrap();
    for (i, s) in speed.iter().enumerate() {
        rec.push(i as f64 * 0.25, &[*s, 0.125 * i as f64]).unwrap();
    }
    rec.finish().unwrap()
}

fn small_report() -> String {
    let before = small("a1", [0.0, 1.0, 2.0, 3.0, 3.0]);
    let after = small("b2", [0.0, 1.0, 2.5, 3.0, 3.25]);
    let tol = FeelTolerance::from_ron_str(
        r#"(
            format_version: 1,
            alignment: SameTicks,
            channels: {
                "speed": (abs: 0.25, rel: 0.0),
                "slip": (abs: 0.0, rel: 0.0, rms: Some(0.5)),
            },
            metrics: [
                (name: "top", kind: Peak, channel: "speed", abs: 0.5, rel: 0.0),
                (name: "end", kind: Final, channel: "speed", abs: 0.0, rel: 0.0625),
                (name: "reach", kind: TimeToThreshold(threshold: 1.75, rising: true), channel: "speed", abs: 0.0, rel: 0.0),
                (name: "never", kind: TimeToThreshold(threshold: 9.0, rising: true), channel: "speed", abs: 0.0, rel: 0.0),
            ],
        )"#,
    )
    .unwrap();
    compare(&before, &after, &tol).unwrap().to_json()
}

const SMALL_REPORT_JSON: &str = r#"{
  "after": {
    "build": "b2",
    "game": "partner-game",
    "rows": 5,
    "scenario": "car-skidpad"
  },
  "alignment": {
    "from_t": 0,
    "hz": null,
    "kind": "same_ticks",
    "lag_s": 0,
    "lag_ticks": 0,
    "samples": 5,
    "to_t": 1
  },
  "before": {
    "build": "a1",
    "game": "partner-game",
    "rows": 5,
    "scenario": "car-skidpad"
  },
  "channels": [
    {
      "abs": 0,
      "at_t": 0,
      "first_sample_failure_t": null,
      "max_abs_err": 0,
      "name": "slip",
      "pass": true,
      "rel": 0,
      "rms": 0,
      "rms_limit": 0.5,
      "unit": "rad"
    },
    {
      "abs": 0.25,
      "at_t": 0.5,
      "first_sample_failure_t": 0.5,
      "max_abs_err": 0.5,
      "name": "speed",
      "pass": false,
      "rel": 0,
      "rms": 0.25,
      "rms_limit": null,
      "unit": "m/s"
    }
  ],
  "first_failure_t": 0.5,
  "format": "feel-report",
  "metrics": [
    {
      "after": 3.25,
      "allowed": 0.1875,
      "before": 3,
      "channel": "speed",
      "delta": 0.25,
      "kind": "final",
      "name": "end",
      "pass": false
    },
    {
      "after": null,
      "allowed": null,
      "before": null,
      "channel": "speed",
      "delta": null,
      "kind": "time_to_threshold",
      "name": "never",
      "pass": true
    },
    {
      "after": 0.375,
      "allowed": 0,
      "before": 0.4375,
      "channel": "speed",
      "delta": -0.0625,
      "kind": "time_to_threshold",
      "name": "reach",
      "pass": false
    },
    {
      "after": 3.25,
      "allowed": 0.5,
      "before": 3,
      "channel": "speed",
      "delta": 0.25,
      "kind": "peak",
      "name": "top",
      "pass": true
    }
  ],
  "pass": false,
  "version": 1
}
"#;

#[test]
fn report_json_is_pinned_and_byte_identical_over_runs_and_threads() {
    let first = small_report();
    assert_eq!(first, SMALL_REPORT_JSON);
    for _ in 0..100 {
        assert_eq!(small_report(), first);
    }
    let threads: Vec<_> = (0..12)
        .map(|_| std::thread::spawn(|| (0..100).map(|_| small_report()).collect::<Vec<_>>()))
        .collect();
    for handle in threads {
        for json in handle.join().unwrap() {
            assert_eq!(json, first);
        }
    }
    // The full-size report is stable too.
    let big = || {
        compare(
            &run("a1", 0, 1.0),
            &run("b2", 2, 1.01),
            &full_spec(Alignment::SameTicks),
        )
        .unwrap()
        .to_json()
    };
    let reference = big();
    for _ in 0..100 {
        assert_eq!(big(), reference);
    }
}

#[test]
fn text_summary_lists_failures_first() {
    let before = small("a1", [0.0, 1.0, 2.0, 3.0, 3.0]);
    let after = small("b2", [0.0, 1.0, 2.5, 3.0, 3.25]);
    let tol = FeelTolerance::from_ron_str(
        r#"(format_version: 1, alignment: SameTicks,
            channels: {"speed": (abs: 0.25, rel: 0.0)},
            metrics: [
                (name: "a_top", kind: Peak, channel: "speed", abs: 0.5, rel: 0.0),
                (name: "z_end", kind: Final, channel: "speed", abs: 0.0, rel: 0.0),
            ])"#,
    )
    .unwrap();
    let text = compare(&before, &after, &tol).unwrap().to_text();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines[0],
        "feel compare: FAIL (1 of 2 metrics and 1 of 1 channels failed)"
    );
    let body: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|l| l.starts_with("FAIL ") || l.starts_with("PASS "))
        .collect();
    assert!(body[0].starts_with("FAIL metric z_end "), "{text}");
    assert!(body[1].starts_with("FAIL channel speed "), "{text}");
    assert!(body[2].starts_with("PASS metric a_top "), "{text}");
}

#[test]
fn parse_write_parse_round_trips_byte_for_byte() {
    let rec = run("a1", 0, 1.0);
    let text = rec.to_text().unwrap();
    let back = Recording::parse(&text).unwrap();
    assert_eq!(back, rec);
    let again = back.to_text().unwrap();
    assert_eq!(again.as_bytes(), text.as_bytes());
    let mut written = Vec::new();
    Recording::parse(&again).unwrap().write(&mut written).unwrap();
    assert_eq!(written, text.as_bytes());
}

#[test]
fn spec_errors_surface_as_errors_not_panics() {
    let a = run("a1", 0, 1.0);
    let mut tol = full_spec(Alignment::SameTicks);
    tol.metrics
        .push(metric("ghost", MetricKind::Peak, "no_such", 0.0, 0.0));
    assert!(matches!(compare(&a, &a, &tol), Err(FeelError::Compare(_))));
    let mut tol = full_spec(Alignment::SameTicks);
    tol.metrics.push(metric(
        "late",
        MetricKind::MeanOver {
            from_s: 9.0,
            to_s: 20.0,
        },
        "speed",
        0.0,
        0.0,
    ));
    let err = compare(&a, &a, &tol).unwrap_err();
    assert!(err.to_string().contains("late"), "{err}");
    let mut tol = full_spec(Alignment::SameTicks);
    tol.format_version = 2;
    assert_eq!(
        compare(&a, &a, &tol).unwrap_err().code(),
        "feel_tolerance_version"
    );
}
