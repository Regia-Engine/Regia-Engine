// SPDX-License-Identifier: MPL-2.0
//! Feel recordings (`.feelrec` v1) and tolerance specs (`.feeltol.ron` v1), ADR-14443: parse with the
//! version checked first, every limit and ordering rule enforced, then the canonical writer.

use regia_feel::{
    Alignment, Channel, ChannelTolerance, FEEL_RECORDING_FORMAT, FEEL_RECORDING_FORMAT_VERSION,
    FEEL_TOLERANCE_FORMAT, FEEL_TOLERANCE_FORMAT_VERSION, FeelTolerance, MetricKind, MetricSpec, Recorder,
    Recording, Unit,
};

use super::{FuzzInput, FuzzTarget};

/// A 60 Hz run with three channels, so a cut through the middle of the text lands inside a row and
/// leaves it short of values.
fn recording_fixture() -> String {
    let mut rec = Recorder::new(vec![
        Channel::new("speed", Unit::MetersPerSecond),
        Channel::new("accel", Unit::MetersPerSecond2),
        Channel::new("yaw", Unit::Radians),
    ]);
    let built = rec
        .meta("game", "partner-game")
        .and_then(|r| r.meta("scenario", "hover-accel"))
        .and_then(|r| r.meta("build", "fixture"))
        .and_then(|r| r.meta("tick_hz", "60"))
        .and_then(|r| r.meta("note", "flat ground, no wind"));
    if built.is_err() {
        return String::new();
    }
    for tick in 0..12u32 {
        let t = f64::from(tick) / 60.0;
        let speed = 20.0 * (1.0 - (-t / 0.8).exp());
        let accel = 25.0 * (-t / 0.8).exp();
        let yaw = 0.125 * f64::from(tick);
        if rec.push(t, &[speed, accel, yaw]).is_err() {
            return String::new();
        }
    }
    rec.finish().and_then(|r| r.to_text()).unwrap_or_default()
}

fn recording_load(text: &str) -> Result<String, String> {
    Recording::parse(text)
        .and_then(|r| r.to_text())
        .map_err(|e| format!("{}: {e}", e.code()))
}

/// A spec with a window, an RMS limit and one metric of every kind.
fn tolerance_fixture() -> String {
    let mut tol = FeelTolerance::new(Alignment::LagSearch { max_lag_s: 0.25 });
    tol.window = Some((0.0, 10.0));
    tol.channels.0.push((
        "speed".into(),
        ChannelTolerance {
            abs: 0.05,
            rel: 0.02,
            rms: Some(0.03),
        },
    ));
    tol.channels.0.push((
        "yaw".into(),
        ChannelTolerance {
            abs: 0.01,
            rel: 0.0,
            rms: None,
        },
    ));
    let kinds = [
        ("speed_peak", MetricKind::Peak),
        ("speed_min", MetricKind::Min),
        ("speed_final", MetricKind::Final),
        (
            "speed_t90",
            MetricKind::TimeToThreshold {
                threshold: 18.0,
                rising: true,
            },
        ),
        (
            "speed_settle",
            MetricKind::SettleTime {
                band: 0.02,
                target: 20.0,
            },
        ),
        ("speed_overshoot", MetricKind::Overshoot { target: 20.0 }),
        ("speed_distance", MetricKind::Integral),
        (
            "speed_mean_early",
            MetricKind::MeanOver {
                from_s: 0.0,
                to_s: 1.5,
            },
        ),
    ];
    for (name, kind) in kinds {
        tol.metrics.push(MetricSpec {
            name: name.into(),
            kind,
            channel: "speed".into(),
            abs: 0.1,
            rel: 0.05,
        });
    }
    tol.to_ron_string().unwrap_or_default()
}

fn tolerance_load(text: &str) -> Result<String, String> {
    FeelTolerance::from_ron_str(text)
        .and_then(|t| t.to_ron_string())
        .map_err(|e| format!("{}: {e}", e.code()))
}

pub(super) fn targets() -> Vec<FuzzTarget> {
    vec![
        FuzzTarget {
            name: "feel_recording_parse",
            format: Some(FEEL_RECORDING_FORMAT),
            format_version: FEEL_RECORDING_FORMAT_VERSION,
            round_trip: true,
            input: FuzzInput::Text {
                fixture: recording_fixture,
                load: recording_load,
            },
        },
        FuzzTarget {
            name: "feel_tolerance_parse",
            format: Some(FEEL_TOLERANCE_FORMAT),
            format_version: FEEL_TOLERANCE_FORMAT_VERSION,
            round_trip: true,
            input: FuzzInput::Text {
                fixture: tolerance_fixture,
                load: tolerance_load,
            },
        },
    ]
}
