// SPDX-License-Identifier: MPL-2.0
//! Determinism of sleep, start-asleep and mass-source state: the optional `SLMS` snapshot section
//! is written only when a world uses them, round-trips mid-run (staged wake events included), and a
//! locked Strict golden covers a start-asleep pile hit by a ball with sleep and wake events folded
//! into the hash and a mid-run scale of a rescaling override body.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::hash::{Mix, STATE_HASH_TAG};
use regia_phys_core::state::{self, restore, snapshot};
use regia_phys_core::world_snapshot::{TAG_SLEEP_MASS, parse_sections};
use regia_phys_core::{
    BodyDef, BodyId, BodyType, MassData, Mode, Shape, ShapeDef, StateHash, Vec3, World, WorldDef,
};

const DT: f32 = 1.0 / 60.0;

fn tags(world: &World) -> Vec<[u8; 4]> {
    let raw = state::to_bytes(world).unwrap();
    let (_, sections) = parse_sections(&raw).unwrap();
    sections.iter().map(|s| s.tag).collect()
}

fn floor(world: &mut World) {
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, -0.5, 0.0),
            ShapeDef::new(Shape::cuboid(30.0, 0.5, 30.0)),
        ))
        .unwrap();
}

fn cube_def(p: Vec3, asleep: bool) -> BodyDef {
    let mut def = BodyDef::new(BodyType::Dynamic, p, ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)));
    def.start_asleep = asleep;
    def
}

/// Floor, a 4-by-5 start-asleep wall, a ball fired at it, and a rescaling override box to the side.
fn golden_scene(mode: Mode) -> (World, BodyId, BodyId) {
    let mut world = World::new(WorldDef {
        mode,
        ..WorldDef::default()
    });
    floor(&mut world);
    let mut first = None;
    for layer in 0..5 {
        for k in 0..4 {
            let p = Vec3::new(k as f32 - 1.5, 0.5 + layer as f32, 0.0);
            let id = world.create_body(&cube_def(p, true)).unwrap();
            first.get_or_insert(id);
        }
    }
    let heavy = world
        .create_body(&cube_def(Vec3::new(6.0, 0.5, 0.0), false))
        .unwrap();
    let unit = world.body_mass_data(heavy);
    let data = MassData {
        mass: 3.0 * unit.mass,
        center: Vec3::new(0.0, -0.1, 0.0),
        inertia: unit.inertia,
    };
    assert!(world.set_mass_override(heavy, data, true));
    let mut ball = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(-0.5, 2.5, -6.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.4)),
    );
    ball.linear_velocity = Vec3::new(0.0, 1.0, 12.0);
    world.create_body(&ball).unwrap();
    (world, heavy, first.unwrap())
}

fn fold_sleep_events(world: &World, mix: &mut Mix) {
    let events = world.sleep_events();
    for list in [events.slept, events.woke] {
        mix.u64(list.len() as u64);
        for e in list {
            mix.u64(e.body_id.index() as u64);
            mix.u64(e.user_data);
        }
    }
}

/// One golden step: the mid-run scale lands between steps 300 and 301.
fn golden_step(world: &mut World, heavy: BodyId, step: usize, mix: &mut Mix) {
    if step == 301 {
        world.set_body_scale(heavy, Vec3::new(1.5, 1.0, 1.25)).unwrap();
    }
    world.step(DT);
    fold_sleep_events(world, mix);
}

fn golden_hash(mode: Mode, steps: usize) -> (u64, usize, usize) {
    let (mut world, heavy, _) = golden_scene(mode);
    let mut mix = Mix::new(STATE_HASH_TAG);
    let (mut slept, mut woke) = (0, 0);
    for step in 1..=steps {
        golden_step(&mut world, heavy, step, &mut mix);
        slept += world.sleep_events().slept.len();
        woke += world.sleep_events().woke.len();
    }
    world.validate().unwrap();
    world.hash_into(&mut mix);
    (mix.finish(), slept, woke)
}

/// Locked Strict golden of the 600-step start-asleep pile run: per-step sleep and wake events and
/// the final world state (22 sleep and 21 wake events over the run). The value is under the
/// `(R * I) * Rᵀ` inertia rotation order; with `Mat3::rotate_tensor` evaluating `R * (I * Rᵀ)` the
/// same run gives `0x03dc_63dd_946d_8620` and the same event counts.
const GOLDEN_SLEEP_MASS_600: u64 = 0x7455_46c1_0737_2fcd;

#[test]
fn strict_golden_start_asleep_pile_hit_600_steps() {
    let (a, slept, woke) = golden_hash(Mode::Strict, 600);
    let (b, _, _) = golden_hash(Mode::Strict, 600);
    let (fast, _, _) = golden_hash(Mode::Fast, 600);
    println!(
        "PLATFORM LEGS: strict_golden_start_asleep_pile_hit_600_steps {a:#018x} slept {slept} woke {woke}"
    );
    assert!(woke > 0, "the ball woke the pile");
    assert_eq!(a, b, "two Strict runs differed");
    assert_eq!(a, fast, "Fast differed from Strict");
    assert_eq!(a, GOLDEN_SLEEP_MASS_600, "golden moved: {a:#018x}");
}

/// A snapshot taken mid-run (with a wake staged between steps) restores to a world that reports the
/// same sleep and wake events and hashes as the original for the rest of the run.
#[test]
fn mid_run_snapshot_round_trip_matches() {
    let (mut world, heavy, pile) = golden_scene(Mode::Strict);
    assert!(
        tags(&world).contains(&TAG_SLEEP_MASS),
        "pending start-asleep bodies are state"
    );
    let mut mix = Mix::new(STATE_HASH_TAG);
    for step in 1..=200 {
        golden_step(&mut world, heavy, step, &mut mix);
    }
    // A wake staged between steps is state the snapshot carries.
    world.wake_body(pile);
    let bytes = snapshot(&world, world.step_count()).unwrap();
    let (_, mut back): (u64, World) = restore(&bytes).unwrap();
    back.validate().unwrap();
    assert_eq!(back.state_hash(), world.state_hash());
    assert_eq!(
        snapshot(&back, back.step_count()).unwrap(),
        bytes,
        "re-save is byte-identical"
    );
    let mut mix_back = mix.clone();
    for step in 201..=600 {
        golden_step(&mut world, heavy, step, &mut mix);
        golden_step(&mut back, heavy, step, &mut mix_back);
        assert_eq!(back.state_hash(), world.state_hash(), "diverged at step {step}");
        assert_eq!(back.sleep_events(), world.sleep_events());
    }
    assert_eq!(mix.finish(), mix_back.finish());
    assert_eq!(back.body_mass_source(heavy), world.body_mass_source(heavy));
    assert_eq!(back.body_scale(heavy), world.body_scale(heavy));
}

/// Worlds that use no new feature write no `SLMS` section, including bodies whose mass came from
/// `set_mass_data` or a density change: the main body record implies their mass source.
#[test]
fn unused_features_write_no_new_section() {
    let mut world = World::new(WorldDef::default());
    floor(&mut world);
    let a = world
        .create_body(&cube_def(Vec3::new(0.0, 0.5, 0.0), false))
        .unwrap();
    let b = world
        .create_body(&cube_def(Vec3::new(2.0, 0.5, 0.0), false))
        .unwrap();
    assert!(!tags(&world).contains(&TAG_SLEEP_MASS));
    let mut data = world.body_mass_data(a);
    data.mass *= 2.0;
    world.set_mass_data(a, data);
    assert!(world.set_body_density(b, 3.0));
    for _ in 0..240 {
        world.step(DT);
    }
    assert_eq!(world.awake_body_count(), 0, "slept");
    assert!(!tags(&world).contains(&TAG_SLEEP_MASS), "{:?}", tags(&world));
    let bytes = snapshot(&world, world.step_count()).unwrap();
    let (_, back): (u64, World) = restore(&bytes).unwrap();
    assert_eq!(back.body_mass_source(a), world.body_mass_source(a));
    assert_eq!(back.body_mass_source(b), world.body_mass_source(b));
    assert_eq!(back.state_hash(), world.state_hash());

    // Start-asleep bodies leave no state once joined; a scaled body does.
    let mut world = World::new(WorldDef::default());
    floor(&mut world);
    let c = world
        .create_body(&cube_def(Vec3::new(0.0, 0.5, 0.0), true))
        .unwrap();
    world.step(DT);
    assert!(!tags(&world).contains(&TAG_SLEEP_MASS));
    world.set_body_scale(c, Vec3::new(1.0, 2.0, 1.0)).unwrap();
    assert!(tags(&world).contains(&TAG_SLEEP_MASS));
}
