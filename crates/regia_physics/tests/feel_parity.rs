// SPDX-License-Identifier: MPL-2.0
//! Feel parity (ADR-14792): every built-in feel scenario (`regia_physics::feel::SCENARIOS`) runs and
//! is compared with its blessed baseline `tests/feel/<scenario>.feelrec` under
//! `tests/feel/<scenario>.feeltol.ron`. Feel numbers never move silently: a change that moves a
//! metric past its tolerance fails here, naming the metric, until someone re-blesses under a new
//! ADR.
//!
//! Re-blessing: write the new ADR number in `tests/feel/BLESSED`, then run with
//! `REGIA_FEEL_BLESS=1`. The bless refuses when a baseline already carries that ADR number, so an
//! old ADR cannot cover a new change. A physics backend replacing the current one runs this same
//! file against the same baselines (`book/agents/feel.md` § Backend parity).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};

use regia_detsim::hover::HoverParams;
use regia_feel::{FeelReport, FeelTolerance, Recording, compare};
use regia_physics::feel::{
    SCENARIOS, default_hover_params, run_scenario, run_scenario_with, write_recording,
};
use regia_physics::vehicle::VehicleConfig;

/// The baseline directory. `REGIA_FEEL_DIR` overrides the source-tree path so the test binary
/// can run where the build machine's paths do not exist (an Android device under
/// `/data/local/tmp`, with the `tests/feel` files pushed next to it).
fn feel_dir() -> PathBuf {
    std::env::var_os("REGIA_FEEL_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/feel"))
}

/// The ADR the baselines are blessed under: the first `ADR-<digits>` word of `BLESSED`.
fn blessed_adr(text: &str) -> Option<&str> {
    text.split_whitespace().find(|word| {
        word.strip_prefix("ADR-")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// The `build` meta of a blessed baseline: `blessed <ADR>`.
fn blessed_build(adr: &str) -> String {
    format!("blessed {adr}")
}

/// Refuses a bless when any existing baseline was already blessed under `adr`.
fn bless_allowed(adr: &str, existing: &[Recording]) -> Result<(), String> {
    let build = blessed_build(adr);
    match existing
        .iter()
        .find(|r| r.meta_value("build") == Some(build.as_str()))
    {
        Some(r) => Err(format!(
            "baseline {:?} is already blessed under {adr}: write the ADR that explains the new feel numbers in \
             tests/feel/BLESSED before re-blessing",
            r.meta_value("scenario").unwrap_or("?")
        )),
        None => Ok(()),
    }
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

fn baseline(name: &str) -> Recording {
    Recording::parse(&read(&feel_dir().join(format!("{name}.feelrec")))).unwrap()
}

fn tolerance(name: &str) -> FeelTolerance {
    FeelTolerance::from_ron_str(&read(&feel_dir().join(format!("{name}.feeltol.ron")))).unwrap()
}

fn check(name: &str, run: &Recording) -> FeelReport {
    compare(&baseline(name), run, &tolerance(name)).unwrap()
}

fn bless() {
    let dir = feel_dir();
    let text = read(&dir.join("BLESSED"));
    let adr = blessed_adr(&text).expect("tests/feel/BLESSED names an ADR-<number>");
    let existing: Vec<Recording> = SCENARIOS
        .iter()
        .filter_map(|name| std::fs::read_to_string(dir.join(format!("{name}.feelrec"))).ok())
        .filter_map(|text| Recording::parse(&text).ok())
        .collect();
    if let Err(reason) = bless_allowed(adr, &existing) {
        panic!("REGIA_FEEL_BLESS refused: {reason}");
    }
    for name in SCENARIOS {
        let run = run_scenario(name, &blessed_build(adr)).unwrap();
        write_recording(&run, &dir.join(format!("{name}.feelrec"))).unwrap();
    }
}

#[test]
fn every_scenario_matches_its_blessed_baseline() {
    if std::env::var("REGIA_FEEL_BLESS").as_deref() == Ok("1") {
        bless();
    }
    let mut failures = Vec::new();
    for name in SCENARIOS {
        let run = run_scenario(name, "test").unwrap();
        let report = check(name, &run);
        if !report.pass {
            failures.push(format!("{name}:\n{}", report.to_text()));
        }
    }
    assert!(failures.is_empty(), "feel moved:\n{}", failures.join("\n"));
}

/// Every tolerance file names at least one metric, and every metric has a value on the baseline:
/// a metric that never fires (a threshold the run never reaches) would pass by having no value on
/// either side.
#[test]
fn every_metric_has_a_baseline_value() {
    for name in SCENARIOS {
        let report = check(name, &baseline(name));
        assert!(report.pass, "{name} against itself:\n{}", report.to_text());
        assert!(!report.metrics.is_empty(), "{name} has no metrics");
        for m in &report.metrics {
            assert!(m.before.is_some(), "{name}: metric {} has no value", m.name);
        }
    }
}

fn perturbed(name: &str, hull: &HoverParams) -> FeelReport {
    let run = run_scenario_with(name, "test", hull, &VehicleConfig::default()).unwrap();
    check(name, &run)
}

#[test]
fn ten_percent_more_thrust_fails_and_names_time_to_cruise() {
    let mut hull = default_hover_params();
    hull.thrust_accel *= 1.1;
    let report = perturbed("hover-accel", &hull);
    assert!(!report.pass, "{}", report.to_text());
    assert!(
        report.failing_metrics().contains(&"time_to_cruise"),
        "{:?}\n{}",
        report.failing_metrics(),
        report.to_text()
    );
    // The text report lists the failing metric before anything that passed.
    let text = report.to_text();
    let line = |name: &str| text.find(&format!(" metric {name} (")).unwrap();
    if let Some(passing) = report.metrics.iter().find(|m| m.pass) {
        assert!(line("time_to_cruise") < line(&passing.name), "{text}");
    }
}

#[test]
fn ten_percent_more_coast_drag_fails_and_names_coast_distance() {
    let mut hull = default_hover_params();
    hull.coast_drag *= 1.1;
    let report = perturbed("hover-coast", &hull);
    assert!(!report.pass, "{}", report.to_text());
    assert!(
        report.failing_metrics().contains(&"coast_distance"),
        "{:?}\n{}",
        report.failing_metrics(),
        report.to_text()
    );
}

#[test]
fn report_json_is_byte_identical_across_runs() {
    for name in SCENARIOS {
        let a = check(name, &run_scenario(name, "test").unwrap()).to_json();
        let b = check(name, &run_scenario(name, "test").unwrap()).to_json();
        assert_eq!(a, b, "{name}");
    }
}

#[test]
fn bless_refuses_an_adr_the_baselines_already_carry() {
    assert_eq!(blessed_adr("ADR-14792\n"), Some("ADR-14792"));
    assert_eq!(blessed_adr("blessed under ADR- and ADR-x1"), None);
    let old = run_scenario("hover-accel", &blessed_build("ADR-14792")).unwrap();
    assert!(bless_allowed("ADR-14792", std::slice::from_ref(&old)).is_err());
    assert!(bless_allowed("ADR-14800", std::slice::from_ref(&old)).is_ok());
    assert!(bless_allowed("ADR-14792", &[]).is_ok(), "the first bless");
    // The committed baselines carry the ADR in BLESSED: re-running the bless without a new ADR is
    // refused.
    let text = read(&feel_dir().join("BLESSED"));
    let adr = blessed_adr(&text).unwrap();
    let existing: Vec<Recording> = SCENARIOS.iter().map(|n| baseline(n)).collect();
    assert!(bless_allowed(adr, &existing).is_err());
}
