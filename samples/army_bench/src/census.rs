// SPDX-License-Identifier: MIT-0
//! Lists why [`regia_app::ScheduleExecutor::DeterministicParallel`] refuses the battle's
//! schedules.
//!
//! The report is the executable order, every ambiguous pair (the two systems and the component
//! or resource they both touch), and the run conditions that force the whole schedule onto one
//! thread. It is printed before any tick loop, so it does not claim a state-hash pin.

use std::fmt::Write as _;

use regia_app::shuffle::AmbiguityReport;
use regia_app::{App, ScheduleExecutor, ScheduleExecutorSetting};
use regia_ecs::ecs::schedule::Schedules;

use crate::config::ArmyConfig;
use crate::headless_app;

/// Drops every `--census` argument. [`ArmyConfig::parse`] does not know the flag: adding a field
/// would break the struct literals the bench tests build by hand.
#[must_use]
pub fn split_census(args: Vec<String>) -> (bool, Vec<String>) {
    let census = args.iter().any(|arg| arg == "--census");
    let rest = args.into_iter().filter(|arg| arg != "--census").collect();
    (census, rest)
}

/// Builds the headless battle, prints the ambiguity census, installs the deterministic executor
/// and steps one frame so the rejection or the plan mode is recorded.
///
/// # Errors
/// The app refused to build, or `--json` could not be written.
pub fn run(config: &ArmyConfig) -> Result<String, String> {
    let mut app = headless_app(config)?;
    app.finish_plugins();
    let conditions = condition_lines(&app);
    let report = app.ambiguity_report();
    let orders = executable_orders(&app);
    app.set_schedule_executor(ScheduleExecutor::DeterministicParallel);
    app.update();
    let text = render(config, &report, &orders, &conditions, &app);
    if let Some(path) = &config.json {
        std::fs::write(path, &text).map_err(|error| format!("{}: {error}", path.display()))?;
    }
    Ok(text)
}

/// Short names of systems and a count of system sets that carry a run condition, taken before
/// the schedules are initialized. Initialization moves conditions out of the graph.
fn condition_lines(app: &App) -> Vec<String> {
    let schedules = app.world().resource::<Schedules>();
    let mut lines = Vec::new();
    for (label, schedule) in schedules.iter() {
        let name = format!("{label:?}");
        let graph = schedule.graph();
        for (_, system, conditions) in graph.systems.iter() {
            if !conditions.is_empty() {
                lines.push(format!("- {name} {}", system.name().shortname()));
            }
        }
        let sets = graph
            .system_sets
            .iter()
            .filter(|(_, _, conditions)| !conditions.is_empty())
            .count();
        if sets > 0 {
            lines.push(format!("- {name} ({sets} system sets have run conditions)"));
        }
    }
    lines.sort();
    lines
}

/// Executable short names after [`App::ambiguity_report`] has initialized each schedule.
fn executable_orders(app: &App) -> Vec<(String, Vec<String>)> {
    let schedules = app.world().resource::<Schedules>();
    let mut orders = Vec::new();
    for (label, schedule) in schedules.iter() {
        let name = format!("{label:?}");
        let Ok(systems) = schedule.systems() else {
            orders.push((name, Vec::new()));
            continue;
        };
        let names = systems
            .map(|(_, system)| system.name().shortname().to_string())
            .collect();
        orders.push((name, names));
    }
    orders.sort_by(|a, b| a.0.cmp(&b.0));
    orders
}

fn render(
    config: &ArmyConfig,
    report: &AmbiguityReport,
    orders: &[(String, Vec<String>)],
    conditions: &[String],
    app: &App,
) -> String {
    let shape = if config.contract {
        format!("army{}", config.units)
    } else {
        "custom".to_owned()
    };
    let mut out = format!(
        "# census contract={shape} units={} lua_vms={} clients={} workers={}\n",
        config.units,
        config.lua_vms,
        config.clients,
        config.workers.name()
    );
    let order_of = |name: &str| {
        orders
            .iter()
            .find(|(schedule, _)| schedule == name)
            .map(|(_, names)| names.as_slice())
            .unwrap_or(&[])
    };
    let mut schedules = report.schedules.clone();
    schedules.sort_by(|a, b| a.schedule.cmp(&b.schedule));
    for schedule in &schedules {
        let _ = writeln!(
            out,
            "## schedule {} systems={} ambiguous={}",
            schedule.schedule,
            schedule.systems,
            schedule.pairs.len()
        );
        let names = order_of(&schedule.schedule);
        let _ = writeln!(out, "order: {}", names.join(", "));
        let mut pairs = schedule.pairs.clone();
        pairs.sort_by(|a, b| a.a.cmp(&b.a).then(a.b.cmp(&b.b)));
        for pair in &pairs {
            if pair.exclusive {
                let _ = writeln!(out, "- {} <-> {} exclusive", pair.a, pair.b);
            } else {
                let _ = writeln!(
                    out,
                    "- {} <-> {} on {}",
                    pair.a,
                    pair.b,
                    pair.conflicts.join(", ")
                );
            }
        }
    }
    if !report.build_errors.is_empty() {
        out.push_str("## build_errors\n");
        for error in &report.build_errors {
            let _ = writeln!(out, "- {error}");
        }
    }
    out.push_str("## conditions\n");
    if conditions.is_empty() {
        out.push_str("- none\n");
    } else {
        for line in conditions {
            let _ = writeln!(out, "{line}");
        }
    }
    out.push_str("## deterministic\n");
    let setting = app.world().resource::<ScheduleExecutorSetting>();
    let mut rows: Vec<(String, String)> = Vec::new();
    for rejection in setting.deterministic_rejections() {
        rows.push((
            rejection.schedule.clone(),
            format!(
                "rejected reason={} pairs={}",
                rejection.reason,
                rejection.pairs.len()
            ),
        ));
    }
    for report in setting.deterministic_schedules() {
        let status = report.status;
        rows.push((
            report.schedule,
            format!(
                "accepted mode={} systems={} waves={} widest={} pool_systems={} work_ns={} wait_ns={} commit_ns={} parallel_jobs={}",
                status.mode.as_str(),
                status.systems,
                status.waves,
                status.widest_wave,
                status.pool_systems,
                status.work_ns,
                status.wait_ns,
                status.commit_ns,
                status.parallel_jobs
            ),
        ));
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    if rows.is_empty() {
        out.push_str("- none\n");
    } else {
        for (schedule, row) in rows {
            let _ = writeln!(out, "- {schedule} {row}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::split_census;

    #[test]
    fn split_census_drops_only_the_flag() {
        let (census, rest) = split_census(
            ["--headless", "--census", "--contract", "army200"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
        );
        assert!(census);
        assert_eq!(rest, ["--headless", "--contract", "army200"]);
        let (absent, same) = split_census(vec!["--headless".to_owned()]);
        assert!(!absent);
        assert_eq!(same, ["--headless"]);
    }
}
