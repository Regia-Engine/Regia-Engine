// SPDX-License-Identifier: MPL-2.0
//! What a refused step of the streaming runtime leaves behind: a plan the planner refuses, a
//! teleport that cannot be written, and an open of a level that is open (spec 78 §§ 7, 8.7).

mod common;

use std::sync::Arc;

use common::*;
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::{ChildOf, Mut};
use regia_scene::Transform;
use regia_scene::stream_grid::CellCoord;
use regia_scene::streaming::{Readiness, StreamTeleported};
use regia_world::format::WorldIndex;
use regia_world::{CellState, WorldStreaming};

fn c(x: i64, z: i64) -> CellCoord {
    CellCoord::new(x, z)
}

fn streaming(app: &mut regia_app::App) -> Mut<'_, WorldStreaming> {
    app.world_mut().resource_mut::<WorldStreaming>()
}

/// A plan the planner refuses changes nothing: no cell of it starts to unload.
#[test]
fn a_refused_plan_leaves_the_loaded_cells_alone() {
    let mut app = app();
    let mut s = settings(150.0, 250.0);
    if let Some(budgets) = s.budgets.as_mut() {
        budgets.vram_budget_bytes = 200;
        budgets.apply_budget_entities = 2;
    }
    let (wanted, kept, leaving) = (c(0, 0), c(3, 0), c(6, 0));
    let mut world = build_with(&app, 7, 1, s, |cell| match cell.x {
        0 | 3 => (1, 1),
        6 => (40, 1),
        _ => (0, 0),
    });
    for cell in &mut world.index.cells {
        cell.vram_bytes = match cell.coord.x {
            6 => 150,
            3 => 10,
            _ => 0,
        };
    }
    world.index.content_hash = WorldIndex::hash_cells(&world.index.cells);
    streaming(&mut app).set_vram_bound(true);
    open(&mut app, &world, 1);
    let source = spawn_source(&mut app, 460.0, 50.0);
    steps(&mut app, 60);
    assert_eq!(state(&app, kept), Some(CellState::Visible));
    assert_eq!(state(&app, leaving), Some(CellState::Visible));

    // The big cell starts to drain over several steps.
    move_to(&mut app, source, 340.0, 50.0);
    steps(&mut app, 2);
    assert_eq!(state(&app, leaving), Some(CellState::Unloading));
    // Its draining bytes alone are over the lowered bound, so a plan with a load is refused.
    let mut budgets = *app
        .world()
        .resource::<WorldStreaming>()
        .budgets(level())
        .expect("open");
    budgets.vram_budget_bytes = 100;
    streaming(&mut app).set_budgets(level(), budgets).expect("valid");
    move_to(&mut app, source, 240.0, 50.0);
    for _ in 0..4 {
        steps(&mut app, 1);
        assert_eq!(state(&app, leaving), Some(CellState::Unloading), "still draining");
        assert_eq!(
            state(&app, kept),
            Some(CellState::Visible),
            "a refused plan unloaded it"
        );
    }
    steps(&mut app, 80);
    assert_eq!(state(&app, leaving), Some(CellState::Unloaded));
    assert_eq!(state(&app, kept), Some(CellState::Visible));
    assert_eq!(state(&app, wanted), Some(CellState::Visible));
}

/// The world position of `entity` under `parent`.
fn world_position(
    app: &regia_app::App,
    parent: regia_ecs::prelude::Entity,
    entity: regia_ecs::prelude::Entity,
) -> Vec3 {
    let at = |e| {
        app.world()
            .get::<Transform>(e)
            .expect("transform")
            .compute_affine()
    };
    (at(parent) * at(entity)).translation.into()
}

/// A queued move puts a parented entity at the world target, not at the target plus its parent. Its
/// own pin goes; a pin the game made for the same place stays.
#[test]
fn a_teleport_moves_a_child_to_the_world_target() {
    let mut app = app();
    let world = build(&app, 3, 1, 1, 1, settings(250.0, 300.0));
    open(&mut app, &world, 1);
    let parent = app
        .world_mut()
        .spawn(Transform {
            translation: Vec3::new(100.0, 2.0, 0.0),
            rotation: Quat::from_rotation_y(1.0),
            scale: Vec3::splat(2.0),
        })
        .id();
    let child = app
        .world_mut()
        .spawn((Transform::default(), ChildOf(parent)))
        .id();
    let target = [150.0, 3.0, 50.0];
    let own = streaming(&mut app)
        .pin("game", target, 1.0, 0, None)
        .expect("pin");
    let pin = streaming(&mut app).pin("tp", target, 1.0, 0, None).expect("pin");
    streaming(&mut app).queue_move(pin, child, target, Readiness::SimReady, 10.0);
    steps(&mut app, 12);
    assert_eq!(streaming(&mut app).queued_moves(), 0);
    let at = world_position(&app, parent, child);
    assert!(
        at.distance(Vec3::new(150.0, 3.0, 50.0)) < 1.0e-3,
        "the child is at {at}"
    );
    assert!(app.world().get::<StreamTeleported>(child).is_some());
    let streaming = app.world().resource::<WorldStreaming>();
    assert!(streaming.pin_info(pin).is_none(), "the move's pin is released");
    assert!(streaming.pin_info(own).is_some(), "the game's own pin stays");
}

/// A move that cannot be written (here its entity has a parent that flattens space, so no local
/// position reaches the target) stays queued with its pin instead of being dropped.
#[test]
fn a_teleport_that_cannot_be_written_keeps_its_pin() {
    let mut app = app();
    let world = build(&app, 3, 1, 1, 1, settings(250.0, 300.0));
    open(&mut app, &world, 1);
    let parent = app
        .world_mut()
        .spawn(Transform {
            scale: Vec3::new(1.0, 0.0, 1.0),
            ..Transform::default()
        })
        .id();
    let child = app
        .world_mut()
        .spawn((Transform::default(), ChildOf(parent)))
        .id();
    let target = [150.0, 3.0, 50.0];
    let pin = streaming(&mut app).pin("tp", target, 1.0, 0, None).expect("pin");
    streaming(&mut app).queue_move(pin, child, target, Readiness::SimReady, 10.0);
    steps(&mut app, 12);
    assert_eq!(streaming(&mut app).queued_moves(), 1);
    assert!(streaming(&mut app).pin_info(pin).is_some());
    let at = app.world().get::<Transform>(child).expect("child").translation;
    assert_eq!(at, Vec3::ZERO, "nothing was written");
    // The parent becomes usable: the move lands.
    app.world_mut()
        .get_mut::<Transform>(parent)
        .expect("parent")
        .scale = Vec3::ONE;
    steps(&mut app, 2);
    let at = world_position(&app, parent, child);
    assert!(
        at.distance(Vec3::new(150.0, 3.0, 50.0)) < 1.0e-3,
        "the child is at {at}"
    );
    assert!(streaming(&mut app).pin_info(pin).is_none());
}

/// A target the origin grid cannot represent moves nothing and keeps the pin.
#[test]
fn a_teleport_past_the_origin_grid_keeps_its_pin() {
    let mut app = app();
    let mut s = settings(250.0, 300.0);
    s.origin.cell_size_m = 1.0;
    let world = build(&app, 1, 1, 1, 1, s);
    open(&mut app, &world, 1);
    let pawn = spawn_source(&mut app, 50.0, 50.0);
    let target = [2.0f64.powi(62), 0.0, 50.0];
    let pin = streaming(&mut app).pin("tp", target, 1.0, 0, None).expect("pin");
    streaming(&mut app).queue_move(pin, pawn, target, Readiness::SimReady, 10.0);
    steps(&mut app, 6);
    let x = app.world().get::<Transform>(pawn).expect("pawn").translation.x;
    assert_eq!(x, 50.0);
    assert!(streaming(&mut app).pin_info(pin).is_some());
    assert_eq!(streaming(&mut app).queued_moves(), 1);
}

/// A despawned entity has nothing to move: the move and its pin go.
#[test]
fn a_teleport_of_a_despawned_entity_releases_its_pin() {
    let mut app = app();
    let world = build(&app, 3, 1, 1, 1, settings(250.0, 300.0));
    open(&mut app, &world, 1);
    let pawn = spawn_source(&mut app, 50.0, 50.0);
    let target = [150.0, 0.0, 50.0];
    let pin = streaming(&mut app).pin("tp", target, 1.0, 0, None).expect("pin");
    streaming(&mut app).queue_move(pin, pawn, target, Readiness::SimReady, 10.0);
    app.world_mut().despawn(pawn);
    steps(&mut app, 12);
    assert_eq!(streaming(&mut app).queued_moves(), 0);
    assert!(streaming(&mut app).pin_info(pin).is_none());
}

/// A second open of an open level is refused and leaves the running level as it was.
#[test]
fn a_second_open_of_an_open_level_keeps_its_entities() {
    let mut app = app();
    let world = build(&app, 2, 1, 3, 1, settings(250.0, 300.0));
    open(&mut app, &world, 1);
    spawn_source(&mut app, 50.0, 50.0);
    steps(&mut app, 8);
    assert_eq!(count_members(&mut app), 6);
    let again = streaming(&mut app).open_level(level(), world.index.clone(), Arc::new(world.source.clone()));
    let error = again.expect_err("the level is open");
    assert!(error.to_string().contains("already open"), "{error}");
    assert_eq!(state(&app, c(0, 0)), Some(CellState::Visible));
    steps(&mut app, 8);
    assert_eq!(count_members(&mut app), 6, "one copy of every cell");
}
