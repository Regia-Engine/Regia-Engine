// SPDX-License-Identifier: MPL-2.0
//! The default app's schedules stay eligible for `DeterministicParallel` (ADR-16559).
//!
//! A schedule named in [`CLEARED`] must have no ambiguous system pair. Adding a system that
//! shares data with another, with no `.before` / `.after` / `.chain`, fails this test instead of
//! silently sending that schedule back to the single-threaded executor.
//!
//! Set `REGIA_CENSUS_OUT` to a file path to write every pair and the executable system order
//! (the order the single-threaded executor runs). The test does not run a frame.

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;

use regia::DefaultPlugins;
use regia_app::prelude::*;
use regia_app::shuffle::AmbiguityReport;
#[cfg(all(feature = "client", feature = "agent", feature = "ui", feature = "procgen"))]
use regia_app::{ScheduleExecutor, ScheduleExecutorSetting};

/// Schedules whose pair list must stay empty. A schedule is added here only after its
/// ambiguities are ordered and the per-tick hashes still match the single-threaded run.
#[cfg(all(feature = "client", feature = "agent", feature = "ui", feature = "procgen"))]
const CLEARED: &[&str] = &[
    "First",
    "Lifecycle",
    "OnLevelUnloading",
    "FixedUpdate",
    "Startup",
    "Render",
    "Last",
    "PreUpdate",
    "Update",
    "PostUpdate",
];

#[cfg(not(all(feature = "client", feature = "agent", feature = "ui", feature = "procgen")))]
const CLEARED: &[&str] = &["First", "Lifecycle", "OnLevelUnloading"];

/// Heavy schedules of `DefaultPlugins` that `DeterministicParallel` must accept (ADR-16664).
#[cfg(all(feature = "client", feature = "agent", feature = "ui", feature = "procgen"))]
const HEAVY_SCHEDULES: &[&str] = &[
    "FixedUpdate",
    "Startup",
    "Render",
    "Last",
    "PreUpdate",
    "Update",
    "PostUpdate",
];

#[cfg(all(feature = "client", feature = "agent", feature = "ui", feature = "procgen"))]
#[test]
fn default_plugins_accepts_every_heavy_schedule_in_deterministic_parallel() {
    let mut app = App::new();
    app.insert_resource(regia::audio::AudioSettings {
        headless: true,
        ..Default::default()
    });
    app.add_plugins(DefaultPlugins);
    app.set_schedule_executor(ScheduleExecutor::DeterministicParallel);
    app.world_mut()
        .get_resource_or_insert_with(ScheduleExecutorSetting::default)
        .deterministic_threads = 4;
    app.finish_plugins();
    app.update();

    let setting = app.world().resource::<ScheduleExecutorSetting>();
    let rejections = setting.deterministic_rejections();
    let refused_heavy: Vec<String> = rejections
        .iter()
        .filter(|r| HEAVY_SCHEDULES.contains(&r.schedule.as_str()))
        .map(|r| {
            format!(
                "deterministic_parallel refused schedule {} ({}, {} ambiguous pairs)",
                r.schedule,
                r.reason,
                r.pairs.len()
            )
        })
        .collect();
    assert!(
        refused_heavy.is_empty(),
        "heavy schedules refused:\n{}",
        refused_heavy.join("\n")
    );
    assert!(
        rejections.is_empty(),
        "unexpected schedules refused: {rejections:?}"
    );
    let schedules = setting.deterministic_schedules();
    for report in &schedules {
        eprintln!(
            "default det_parallel {}: mode={} systems={} waves={} widest={} pool={}",
            report.schedule,
            report.status.mode.as_str(),
            report.status.systems,
            report.status.waves,
            report.status.widest_wave,
            report.status.pool_systems,
        );
    }
    let accepted: std::collections::HashSet<&str> = schedules.iter().map(|s| s.schedule.as_str()).collect();
    for name in HEAVY_SCHEDULES {
        assert!(
            accepted.contains(name),
            "heavy schedule {name} was not accepted by deterministic_parallel (accepted: {accepted:?})"
        );
    }
}

#[test]
fn default_plugins_keep_cleared_schedules_unambiguous() {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins);
    app.finish_plugins();
    let report = app.ambiguity_report();
    if let Ok(path) = std::env::var("REGIA_CENSUS_OUT") {
        write_census(Path::new(&path), "default", &app, &report);
    }
    assert_cleared(&report);
}

/// A scene with terrain and water adds systems to the default schedules, and with them bevy picks
/// another order for systems that no edge orders. Those orders are recorded as well.
///
/// With `REGIA_CENSUS_OUT` the census goes to that path with the extension `terrain.md`.
#[cfg(feature = "client")]
#[test]
fn terrain_and_water_keep_cleared_schedules_unambiguous() {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins)
        .add_plugins((regia_terrain::TerrainPlugin, regia_terrain::WaterPlugin));
    app.finish_plugins();
    let report = app.ambiguity_report();
    if let Ok(path) = std::env::var("REGIA_CENSUS_OUT") {
        write_census(
            &Path::new(&path).with_extension("terrain.md"),
            "terrain and water",
            &app,
            &report,
        );
    }
    assert_cleared(&report);
}

#[track_caller]
fn assert_cleared(report: &AmbiguityReport) {
    for name in CLEARED {
        let found = report
            .schedules
            .iter()
            .find(|schedule| schedule.schedule == *name)
            .unwrap_or_else(|| panic!("{name} is not in the ambiguity report"));
        assert!(
            found.pairs.is_empty(),
            "{name} has {} ambiguous pairs again; the first is {:?}",
            found.pairs.len(),
            found.pairs.first()
        );
    }
}

/// `ResidencyPlugin` adds its `First` system only when the keeper starts, which happens on Linux
/// and Android unless `REGIA_KEEP_RESIDENT` turns it off. The pinned schedules must stay
/// unambiguous without that system. The variable is read when the app is built, so the check runs
/// in a child process of this test binary.
#[cfg(target_os = "linux")]
#[test]
fn cleared_schedules_stay_unambiguous_without_the_residency_keeper() {
    let exe = std::env::current_exe().expect("the path of this test binary");
    let out = std::process::Command::new(exe)
        .args([
            "--exact",
            "default_plugins_keep_cleared_schedules_unambiguous",
            "--nocapture",
        ])
        .env("REGIA_KEEP_RESIDENT", "0")
        .env_remove("REGIA_CENSUS_OUT")
        .output()
        .expect("run this test binary again");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn write_census(path: &Path, label: &str, app: &App, report: &AmbiguityReport) {
    let mut out = String::new();
    let _ = writeln!(out, "# {label}");
    let _ = writeln!(out, "{}", report.to_markdown(report.total().saturating_add(1)));
    let _ = writeln!(out, "# pairs");
    for schedule in &report.schedules {
        for pair in &schedule.pairs {
            let shared = if pair.exclusive {
                "whole world".to_owned()
            } else {
                pair.conflicts.join(", ")
            };
            let _ = writeln!(out, "{}\t{}\t{}\t{}", schedule.schedule, pair.a, pair.b, shared);
        }
    }
    let _ = writeln!(out, "# executable order");
    if let Some(schedules) = app.world().get_resource::<Schedules>() {
        let mut blocks = Vec::new();
        for (schedule_label, schedule) in schedules.iter() {
            let mut lines = Vec::new();
            match schedule.systems() {
                Ok(systems) => {
                    for (_, system) in systems {
                        lines.push(system.name().shortname().to_string());
                    }
                }
                Err(_) => lines.push("(not initialized)".to_owned()),
            }
            blocks.push((format!("{schedule_label:?}"), lines));
        }
        blocks.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, lines) in blocks {
            let _ = writeln!(out, "## {name}");
            for line in lines {
                let _ = writeln!(out, "- {line}");
            }
        }
    }
    let tmp = path.with_extension("tmp");
    let mut file = std::fs::File::create(&tmp).unwrap_or_else(|err| {
        panic!("create {}: {err}", tmp.display());
    });
    file.write_all(out.as_bytes())
        .unwrap_or_else(|err| panic!("write {}: {err}", tmp.display()));
    drop(file);
    std::fs::rename(&tmp, path).unwrap_or_else(|err| {
        panic!("rename {} -> {}: {err}", tmp.display(), path.display());
    });
}
