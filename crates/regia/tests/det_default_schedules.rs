// SPDX-License-Identifier: MPL-2.0
//! The deterministic parallel executor accepts every schedule of the default plugins.
//!
//! It refuses a schedule that holds two systems with conflicting access and no order between them, and
//! runs that schedule single-threaded. A new engine system that shares data with another one needs a place
//! in the order (`crates/regia_internal/src/det_pin_order.rs`, `book/agents/deterministic-parallel.md`); without
//! one this test names the schedule and the pairs.

use regia::DefaultPlugins;
use regia_app::{App, ScheduleExecutor, ScheduleExecutorSetting};

/// Pairs printed per refused schedule; the count in front of them is the full one.
const PAIRS_SHOWN: usize = 40;
/// Characters printed per schedule that does not build.
#[cfg(feature = "client")]
const ERROR_SHOWN: usize = 200;

fn default_app() -> App {
    let mut app = App::new();
    #[cfg(feature = "client")]
    app.insert_resource(regia::audio::AudioSettings {
        headless: true,
        ..Default::default()
    });
    app.add_plugins(DefaultPlugins);
    app
}

#[test]
fn default_plugins_have_no_refused_schedule() {
    let mut app = default_app();
    // Requested by name, so the environment and a single-threaded platform default do not skip the check.
    app.set_schedule_executor(ScheduleExecutor::DeterministicParallel);
    app.finish_plugins();
    app.update();

    let setting = app.world().resource::<ScheduleExecutorSetting>();
    assert_eq!(setting.applied(), ScheduleExecutor::DeterministicParallel);
    let refused = setting.deterministic_rejections();
    let total: usize = refused.iter().map(|r| r.pairs.len()).sum();
    let lines: Vec<String> = refused
        .iter()
        .map(|r| {
            let shown: Vec<String> = r
                .pairs
                .iter()
                .take(PAIRS_SHOWN)
                .map(|pair| format!("{} <-> {}", pair.a, pair.b))
                .collect();
            format!(
                "{} ({}, {} pairs): {}",
                r.schedule,
                r.reason,
                r.pairs.len(),
                shown.join(", ")
            )
        })
        .collect();
    assert!(
        refused.is_empty(),
        "{} schedules refused, {total} unordered pairs\n{}",
        refused.len(),
        lines.join("\n")
    );
    assert!(
        !setting.deterministic_schedules().is_empty(),
        "no schedule runs on the deterministic executor"
    );
}

/// The plugins a game adds itself carry their own orders. None of them may contradict the order of the
/// default plugins: a cycle fails the whole schedule.
#[cfg(feature = "client")]
#[test]
fn optional_plugins_build_next_to_the_default_order() {
    use regia_framework as fw;

    let mut app = default_app();
    app.add_plugins((
        regia_scene::ScenePlugin,
        regia_physics::PhysicsPlugin,
        regia_animation::AnimationPlugin,
        fw::skinning::SkinnedMeshPlugin,
        fw::character::CharacterPlugin,
        fw::camera::CameraPlugin,
        fw::player::PlayerPlugin,
        fw::script::ScriptPlugin,
    ));
    app.add_plugins((
        fw::ragdoll::RagdollPlugin,
        fw::sequencer::SequencerPlugin,
        fw::damage::DamagePlugin,
        fw::timers::TimerPlugin,
        fw::tween::TweenPlugin,
        fw::coroutine::CoroutinePlugin,
        fw::explosion::ExplosionPlugin,
        fw::traversal::TraversalPlugin,
    ));
    app.add_plugins((
        regia_physics::vehicle::VehiclePlugin,
        regia_physics::destruction::DestructionPlugin::default(),
        fw::destruction_draw::DestructionDrawPlugin,
        fw::physics_audio::PhysicsAudioPlugin,
        fw::foliage_contact::FoliageContactPlugin,
        fw::buoyancy::BuoyancyPlugin,
        fw::aircraft::AircraftPlugin,
        fw::spectator::SpectatorPlugin,
    ));
    app.add_plugins((regia_terrain::TerrainPlugin, regia_terrain::WaterPlugin));
    app.finish_plugins();

    // The full error lists node keys only, thousands of them.
    let errors: Vec<String> = app
        .ambiguity_report()
        .build_errors
        .iter()
        .map(|error| error.chars().take(ERROR_SHOWN).collect())
        .collect();
    assert!(
        errors.is_empty(),
        "schedules that do not build:\n{}",
        errors.join("\n")
    );
}
