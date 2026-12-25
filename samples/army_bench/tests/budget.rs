// SPDX-License-Identifier: MIT-0
//! The measurements behind the `army200_*` rows of `docs/perf/budgets.ron`. Run by hand or by
//! `cargo xtask perf-budgets` in release; each prints one line and checks no time.

use army_bench::{ArmyConfig, Mode, measure, render, run_headless};

#[test]
#[ignore = "a release measurement: cargo test -p army_bench --release --test budget -- --ignored"]
fn army200_tick() {
    measure::install_subscriber();
    let config = ArmyConfig {
        mode: Mode::Headless,
        ..ArmyConfig::default()
    };
    let outcome = run_headless(&config, |_, _| {}).expect("the bench runs");
    println!("{}", outcome.line(&config));
}

#[test]
#[ignore = "a release measurement that needs a GPU: cargo test -p army_bench --release --test budget -- --ignored"]
fn army200_frame() {
    measure::install_subscriber();
    let config = ArmyConfig {
        mode: Mode::Offscreen,
        ..ArmyConfig::default()
    };
    let outcome = render::run_offscreen(&config).expect("the bench runs");
    println!("{}", outcome.line(&config));
}
