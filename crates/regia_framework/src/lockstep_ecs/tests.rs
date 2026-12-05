// SPDX-License-Identifier: MPL-2.0
use regia_detsim::hash::Systems;
use serde::{Deserialize, Serialize};

use super::*;
use crate::desync_hash::{DesyncRows, desync_rows};

#[derive(Component, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
struct Pos {
    x: i64,
    y: i64,
}

#[derive(Component, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
struct Vel {
    dx: i64,
    dy: i64,
}

#[derive(Component, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
struct Hp(u32);

/// The sim's step counter and its LCG state (both lockstep state).
#[derive(Resource, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
struct Sim {
    step: u64,
    rng: u64,
}

/// A presentation entity: never hashed, never saved.
#[derive(Component)]
struct Camera;

const SYSTEMS: Systems<2> = Systems::new(["movement", "combat"]);
const ARENA: i64 = 1000;

fn lcg(state: &mut u64) -> u64 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    *state >> 33
}

fn movement(mut units: Query<(&mut Pos, &mut Vel), With<DetEntityId>>) {
    for (mut pos, mut vel) in &mut units {
        pos.x += vel.dx;
        pos.y += vel.dy;
        if !(0..=ARENA).contains(&pos.x) {
            vel.dx = -vel.dx;
            pos.x = pos.x.clamp(0, ARENA);
        }
        if !(0..=ARENA).contains(&pos.y) {
            vel.dy = -vel.dy;
            pos.y = pos.y.clamp(0, ARENA);
        }
    }
}

/// Damage by cell, despawn the dead, spawn a newcomer every 5 steps: ids are freed and reused.
fn combat(
    mut commands: Commands,
    mut sim: ResMut<Sim>,
    mut units: Query<(Entity, &Pos, &mut Hp, &DetEntityId)>,
) {
    sim.step += 1;
    let mut rows: Vec<_> = units.iter_mut().collect();
    // Id order, so despawns (and so the free list) follow ids, never query order.
    rows.sort_by_key(|(_, _, _, id)| **id);
    for (entity, pos, mut hp, _) in rows {
        let hit = u32::try_from(((pos.x / 100) + (pos.y / 100)) % 3).unwrap_or(0);
        hp.0 = hp.0.saturating_sub(hit);
        if hp.0 == 0 {
            commands.despawn_det(entity);
        }
    }
    if sim.step.is_multiple_of(5) {
        let r = lcg(&mut sim.rng);
        commands.spawn_det((
            Pos {
                x: (r % 1000) as i64,
                y: ((r >> 10) % 1000) as i64,
            },
            Vel {
                dx: (r % 17) as i64 - 8,
                dy: ((r >> 5) % 17) as i64 - 8,
            },
            Hp(20 + (r % 30) as u32),
        ));
    }
}

fn plugin() -> DesyncHashPlugin<2> {
    DesyncHashPlugin::lockstep(SYSTEMS)
        .lockstep_component::<Pos>("movement")
        .lockstep_component::<Vel>("movement")
        .lockstep_component::<Hp>("combat")
        .lockstep_resource::<Sim>("combat")
        .in_schedule(Update)
        .after(combat)
}

/// The toy sim: 8 units spawned with `spawn_det`; `presentation` camera entities are spawned first,
/// between the units and after them, in the order `presentation` gives.
fn app(plugin: DesyncHashPlugin<2>, presentation: &[usize]) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .insert_resource(Sim { step: 0, rng: 42 })
        .add_systems(Update, (movement, combat).chain())
        .add_plugins(plugin);
    let mut extra = presentation.iter();
    let camera = |world: &mut World, n: usize| {
        for k in 0..n {
            // Some cameras carry a `Pos` too: only the id decides whether an entity is hashed.
            if k % 2 == 0 {
                world.spawn((Camera, Pos { x: k as i64, y: 0 }));
            } else {
                world.spawn(Camera);
            }
        }
    };
    let world = app.world_mut();
    camera(world, extra.next().copied().unwrap_or(0));
    for i in 0..8i64 {
        spawn_det_in(
            world,
            (
                Pos {
                    x: i * 97,
                    y: i * 131,
                },
                Vel { dx: i - 4, dy: 3 - i },
                Hp(15 + i as u32),
            ),
        )
        .expect("ids");
        if i == 3 {
            camera(world, extra.next().copied().unwrap_or(0));
        }
    }
    camera(world, extra.next().copied().unwrap_or(0));
    app
}

fn rows(app: &App) -> DesyncRows {
    desync_rows(app.world(), None, crate::desync_hash::MAX_TRACE_ROWS).expect("hash installed")
}

fn words(app: &App) -> Vec<u64> {
    rows(app).rows.last().map(|r| r.words.clone()).unwrap_or_default()
}

fn steps(app: &mut App, n: usize) {
    for _ in 0..n {
        app.update();
    }
}

fn lockstep_count(app: &mut App) -> usize {
    app.world_mut()
        .query_filtered::<Entity, With<DetEntityId>>()
        .iter(app.world())
        .count()
}

#[test]
fn spawn_det_issues_ids_in_command_order_and_frees_on_despawn() {
    let mut world = World::new();
    world.insert_resource(DetIds::new(8));
    let mut commands = world.commands();
    let a = commands.spawn_det(Hp(1)).id();
    let b = commands.spawn_det(Hp(2)).id();
    commands.despawn_det(a);
    let c = commands.spawn_det(Hp(3)).id();
    world.flush();
    assert_eq!(world.get::<DetEntityId>(b).map(|d| d.id()), Some(2));
    // `a`'s id 1 went back to the free list before `c` was issued: FIFO reuse, next generation.
    assert_eq!(
        world.get::<DetEntityId>(c).map(|d| d.0),
        Some(DetHandle { id: 1, generation: 1 })
    );
    assert!(world.get_entity(a).is_err());
    // A plain despawn frees the id too.
    assert!(despawn_det_in(&mut world, b));
    let (_, d) = spawn_det_in(&mut world, Hp(4)).expect("an id");
    assert_eq!(d.0, DetHandle { id: 2, generation: 1 });
    assert_eq!(world.resource::<DetIds>().0.live_count(), 2);
}

#[test]
fn spawn_det_past_the_cap_despawns_the_entity() {
    let mut world = World::new();
    world.insert_resource(DetIds::new(1));
    assert!(spawn_det_in(&mut world, Hp(1)).is_ok());
    assert_eq!(
        spawn_det_in(&mut world, Hp(2)).map(|_| ()),
        Err(DetIdsFull { cap: 1 })
    );
    let late = world.commands().spawn_det(Hp(3)).id();
    world.flush();
    assert!(
        world.get_entity(late).is_err(),
        "refused spawns do not leave an id-less entity"
    );
}

#[test]
fn det_entity_ids_make_hashes_independent_of_presentation_spawns() {
    let mut a = app(plugin(), &[]);
    // Peer B spawns 50 camera/UI entities: 20 before the units, 25 between them, 5 after.
    let mut b = app(plugin(), &[20, 25, 5]);
    for step in 0..120 {
        a.update();
        b.update();
        // Presentation keeps spawning and despawning on B only.
        if step % 3 == 0 {
            b.world_mut().spawn((Camera, Pos { x: step, y: step }));
        }
        assert_eq!(
            words(&a),
            words(&b),
            "step {step}: presentation moved a lockstep word"
        );
    }
    assert!(lockstep_count(&mut a) > 8, "the sim spawned newcomers");
    assert_eq!(rows(&a).rows, rows(&b).rows);

    // Control: ordered by the ECS entity id (the base default), the same presentation splits the words.
    let entity_order = || {
        DesyncHashPlugin::new(SYSTEMS)
            .component::<Pos>("movement")
            .component::<Hp>("combat")
            .in_schedule(Update)
            .after(combat)
    };
    let mut a = app(entity_order(), &[]);
    let mut b = app(entity_order(), &[20, 25, 5]);
    a.update();
    b.update();
    assert_ne!(
        words(&a),
        words(&b),
        "entity-id order depends on presentation spawns"
    );
}

#[test]
fn save_restore_lockstep_world_resumes_bit_identically() {
    let mut run = app(plugin(), &[3, 4, 5]);
    steps(&mut run, 100);
    let snapshot = save_lockstep_world(run.world()).expect("saved");
    let at = rows(&run).newest;
    assert_eq!(at, Some(100));
    steps(&mut run, 300);
    let uninterrupted = rows(&run);
    let lockstep_after = lockstep_count(&mut run);

    // A late joiner: a fresh app with other presentation spawns and its own (different) start.
    let mut joiner = app(plugin(), &[11]);
    steps(&mut joiner, 7);
    let restored = load_lockstep_world(joiner.world_mut(), &snapshot).expect("restored");
    assert_eq!(restored.tick, 100);
    assert_eq!(restored.recorded, 100);
    // The restored world saves back to the same bytes (ids, rows, step count and newest row).
    assert_eq!(save_lockstep_world(joiner.world()).expect("saved"), snapshot);
    steps(&mut joiner, 300);
    let resumed = rows(&joiner);
    assert_eq!(resumed.newest, uninterrupted.newest, "the step labels continue");
    assert_eq!(
        resumed.rows, uninterrupted.rows,
        "every word of the newest 96 steps"
    );
    assert_eq!(lockstep_count(&mut joiner), lockstep_after);

    // A rollback in the same world: back to step 100 and forward again.
    load_lockstep_world(run.world_mut(), &snapshot).expect("rolled back");
    steps(&mut run, 300);
    assert_eq!(rows(&run).rows, uninterrupted.rows);

    // Saving never changes the world, and the same state saves to the same bytes.
    let again = save_lockstep_world(run.world()).expect("saved");
    assert_eq!(again, save_lockstep_world(joiner.world()).expect("saved"));
}

#[test]
fn restore_refuses_a_different_component_set() {
    let mut full = app(plugin(), &[]);
    steps(&mut full, 10);
    let snapshot = save_lockstep_world(full.world()).expect("saved");

    // Another component set: no `Vel` column.
    let fewer = DesyncHashPlugin::lockstep(SYSTEMS)
        .lockstep_component::<Pos>("movement")
        .lockstep_component::<Hp>("combat")
        .lockstep_resource::<Sim>("combat")
        .in_schedule(Update)
        .after(combat);
    let mut other = app(fewer, &[]);
    steps(&mut other, 3);
    let before = save_lockstep_world(other.world()).expect("saved");
    let error = load_lockstep_world(other.world_mut(), &snapshot).expect_err("refused");
    assert_eq!(error.code(), "snapshot_component_mismatch", "{error}");
    assert_eq!(
        save_lockstep_world(other.world()).expect("saved"),
        before,
        "the world is untouched"
    );

    // The same set registered under another system name is another set too.
    let renamed = DesyncHashPlugin::lockstep(SYSTEMS)
        .lockstep_component::<Pos>("combat")
        .lockstep_component::<Vel>("movement")
        .lockstep_component::<Hp>("combat")
        .lockstep_resource::<Sim>("combat")
        .in_schedule(Update);
    let mut renamed = app(renamed, &[]);
    let error = load_lockstep_world(renamed.world_mut(), &snapshot).expect_err("refused");
    assert_eq!(error.code(), "snapshot_component_mismatch");

    // A hash-only column cannot be saved.
    let hash_only = DesyncHashPlugin::lockstep(SYSTEMS)
        .component::<Pos>("movement")
        .in_schedule(Update);
    let hash_only = app(hash_only, &[]);
    let error = save_lockstep_world(hash_only.world()).expect_err("refused");
    assert_eq!(error.code(), "snapshot_column_not_restorable");
}

#[test]
fn damaged_or_foreign_snapshots_leave_the_world_untouched() {
    let mut run = app(plugin(), &[]);
    steps(&mut run, 20);
    let snapshot = save_lockstep_world(run.world()).expect("saved");
    steps(&mut run, 5);
    let before = save_lockstep_world(run.world()).expect("saved");

    let mut flipped = snapshot.clone();
    let last = flipped.len() - 1;
    flipped[last] ^= 1;
    let error = load_lockstep_world(run.world_mut(), &flipped).expect_err("refused");
    assert_eq!(error.code(), "bad_hash");
    let error = load_lockstep_world(run.world_mut(), &snapshot[..snapshot.len() - 3]).expect_err("refused");
    assert_eq!(error.code(), "truncated");
    let foreign = regia_detsim::state::snapshot(&DetIdAllocator::<u32>::new(4), 1).expect("framed");
    let error = load_lockstep_world(run.world_mut(), &foreign).expect_err("refused");
    assert_eq!(error.code(), "bad_tag");
    assert_eq!(save_lockstep_world(run.world()).expect("saved"), before);

    let mut bare = World::new();
    let error = load_lockstep_world(&mut bare, &snapshot).expect_err("refused");
    assert_eq!(error.code(), "no_lockstep_world");
}

#[test]
fn hand_inserted_ids_are_refused_at_save() {
    let mut run = app(plugin(), &[]);
    run.update();
    let world = run.world_mut();
    let (_, id) = spawn_det_in(world, Hp(3)).expect("an id");
    // A copy of a live handle on a second entity.
    world.spawn((Hp(4), id));
    let error = save_lockstep_world(run.world()).expect_err("refused");
    assert_eq!(error.code(), "snapshot_bad_ids", "{error}");
}

fn writer_a(mut q: Query<&mut Pos>) {
    for mut p in &mut q {
        p.x += 1;
    }
}

fn writer_b(mut q: Query<&mut Pos>) {
    for mut p in &mut q {
        p.x *= 2;
    }
}

/// Not registered: two writers of it in any order are not the lockstep check's business.
#[derive(Component)]
struct Sparkle(u8);

fn sparkle_a(mut q: Query<&mut Sparkle>) {
    for mut s in &mut q {
        s.0 = s.0.wrapping_add(1);
    }
}

fn sparkle_b(mut q: Query<&mut Sparkle>) {
    for mut s in &mut q {
        s.0 = s.0.wrapping_mul(3);
    }
}

fn ambiguity_app(ordered: bool) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    if ordered {
        app.add_systems(Update, (writer_a, writer_b).chain());
    } else {
        app.add_systems(Update, (writer_a, writer_b));
    }
    app.add_systems(Update, (sparkle_a, sparkle_b));
    app.add_plugins(
        DesyncHashPlugin::lockstep(SYSTEMS)
            .lockstep_component::<Pos>("movement")
            .in_schedule(Update)
            .after(writer_a)
            .after(writer_b),
    );
    app
}

#[test]
fn ambiguous_lockstep_systems_are_reported() {
    let mut app = ambiguity_app(false);
    let found = lockstep_schedule_ambiguities(app.world_mut(), Update.intern());
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].first.contains("writer_a") && found[0].second.contains("writer_b"),
        "{}",
        found[0]
    );
    assert!(
        found[0].on.iter().all(|name| name.contains("Pos")),
        "{}",
        found[0]
    );

    let mut app = ambiguity_app(true);
    assert_eq!(
        lockstep_schedule_ambiguities(app.world_mut(), Update.intern()),
        Vec::new()
    );
    assert_lockstep_schedule_unambiguous(&mut app);
    // The toy sim is ordered too.
    assert_lockstep_schedule_unambiguous(&mut app_for_check());
}

fn app_for_check() -> App {
    app(plugin(), &[])
}

#[test]
#[should_panic(expected = "unordered system pair")]
fn assert_lockstep_schedule_unambiguous_panics_on_an_ambiguity() {
    assert_lockstep_schedule_unambiguous(&mut ambiguity_app(false));
}

#[test]
#[cfg_attr(
    not(debug_assertions),
    ignore = "the plugin checks the schedule in debug builds only"
)]
#[should_panic(expected = "unordered system pair")]
fn debug_builds_refuse_an_ambiguous_lockstep_schedule_at_finish() {
    let mut app = ambiguity_app(false);
    app.finish_plugins();
}
