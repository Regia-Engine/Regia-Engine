// SPDX-License-Identifier: MIT-0
//! The windowed battle runs its own order next to the order of `DefaultPlugins`. The two may not
//! contradict each other: a cycle fails the whole schedule.

use army_bench::config::Churn;
use army_bench::{ArmyConfig, ArmyPlugin, add_engine_plugins};
use regia_app::App;
use regia_audio::AudioSettings;

/// Characters printed per schedule that does not build; the full error lists node keys only.
const ERROR_SHOWN: usize = 200;

fn build_errors(config: &ArmyConfig) -> Vec<String> {
    let mut app = App::new();
    app.insert_resource(AudioSettings {
        headless: true,
        ..AudioSettings::default()
    });
    // The order of `render::run_windowed`: default plugins, the game, then the engine plugins.
    app.add_plugins(regia::DefaultPlugins).add_plugins(ArmyPlugin {
        config: config.clone(),
        draw: true,
    });
    add_engine_plugins(&mut app, config).expect("engine plugins");
    app.finish_plugins();
    app.ambiguity_report()
        .build_errors
        .iter()
        .map(|error| error.chars().take(ERROR_SHOWN).collect())
        .collect()
}

fn small() -> ArmyConfig {
    ArmyConfig {
        units: 8,
        ..ArmyConfig::default()
    }
}

fn assert_builds(config: &ArmyConfig) {
    let errors = build_errors(config);
    assert!(
        errors.is_empty(),
        "schedules that do not build:\n{}",
        errors.join("\n")
    );
}

#[test]
fn windowed_battle_with_net_builds() {
    let config = small();
    assert!(config.clients > 0);
    assert_builds(&config);
}

#[test]
fn windowed_battle_without_net_builds() {
    assert_builds(&ArmyConfig {
        clients: 0,
        ..small()
    });
}

#[test]
fn windowed_battle_with_churn_builds() {
    assert_builds(&ArmyConfig {
        churn: Some(Churn::Steady),
        ..small()
    });
}
