// SPDX-License-Identifier: MPL-2.0
//! Hover on triangle floors, ceilings, moving bodies and per-triangle surface tags.
//!
//! Untagged queries with no ceiling gap stay on the historical floor path. Tags, body rise and
//! the ceiling clamp are opt-in.

use regia_phys_core::geom::TerrainHeight;
use regia_phys_core::geom::tris::{LayeredGroundParams, StaticTriSet};
use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::hover::{
    HoverClass, HoverGround, HoverInput, HoverOutcome, HoverParams, HoverRules, HoverState, step_hover,
};
use regia_phys_core::linalg::{Transform, Vec3};
use regia_phys_core::query::floor::{
    FloorBodyPolicy, FloorHitId, FloorKind, FloorQuery, FloorUnderParams, FloorUnderRule, SurfaceTag,
};
use regia_phys_core::query::layered::{LayeredGround, combine_fingerprints};
use regia_phys_core::query::unified::BruteForceBodyBackend;
use regia_phys_core::state;
use regia_phys_core::{BodyDef, BodyId, BodyType, Mode, Shape, ShapeDef, World, WorldDef};

const DT: f32 = 1.0 / 60.0;

struct Flat(f32);

impl TerrainHeight for Flat {
    fn height(&self, _x: f32, _z: f32) -> Option<f32> {
        Some(self.0)
    }
    fn base_height(&self, _x: f32, _z: f32) -> Option<f32> {
        Some(self.0)
    }
    fn gradient(&self, _x: f32, _z: f32) -> Option<[f32; 2]> {
        Some([0.0; 2])
    }
}

struct VoidTerrain;

impl TerrainHeight for VoidTerrain {
    fn height(&self, _x: f32, _z: f32) -> Option<f32> {
        None
    }
    fn base_height(&self, _x: f32, _z: f32) -> Option<f32> {
        None
    }
    fn gradient(&self, _x: f32, _z: f32) -> Option<[f32; 2]> {
        None
    }
}

fn build(floors: &[[[f32; 3]; 3]], solid: &[[[f32; 3]; 3]]) -> StaticTriSet {
    StaticTriSet::build(floors, solid, &[], LayeredGroundParams::default()).expect("triangle set")
}

/// Upward flat quad. `(0, 1)` in xz lies in the first triangle.
fn flat_quad(y: f32) -> [[[f32; 3]; 3]; 2] {
    [
        [[-8.0, y, -8.0], [-8.0, y, 8.0], [8.0, y, 8.0]],
        [[-8.0, y, -8.0], [8.0, y, 8.0], [8.0, y, -8.0]],
    ]
}

/// Sloped quad, height `2 + 0.5 * x`. At x = 0 the floor is 2.
fn ramp_quad() -> [[[f32; 3]; 3]; 2] {
    [
        [[-4.0, 0.0, -4.0], [-4.0, 0.0, 4.0], [4.0, 4.0, 4.0]],
        [[-4.0, 0.0, -4.0], [4.0, 4.0, 4.0], [4.0, 4.0, -4.0]],
    ]
}

/// Downward solid quad (a ceiling) at `y`.
fn ceiling_quad(y: f32) -> [[[f32; 3]; 3]; 2] {
    [
        [[-8.0, y, -8.0], [8.0, y, 8.0], [-8.0, y, 8.0]],
        [[-8.0, y, -8.0], [8.0, y, -8.0], [8.0, y, 8.0]],
    ]
}

fn tuning(mode: Mode, jump_impulse: f32) -> HoverParams {
    HoverParams {
        mode,
        jump_impulse,
        ..HoverParams::default()
    }
}

fn craft_at(pos: Vec3, accel_jump: f32) -> HoverState {
    let mut state = HoverState::new(HoverClass::default());
    state.pose.position = pos;
    state.params.accel_jump = accel_jump;
    state
}

fn step_at(
    state: &mut HoverState,
    ground: &impl HoverGround,
    tuning: &HoverParams,
    input: &HoverInput,
) -> HoverOutcome {
    step_hover(state, input, ground, tuning, HoverRules::AxisSpringLaw).expect("hover step")
}

struct Run {
    end: HoverState,
    max_y: f32,
    first_surface: SurfaceTag,
}

fn run_on(ground: &impl HoverGround, mode: Mode, start: Vec3, steps: u32, jump: bool) -> Run {
    let accel_jump = if jump { 8.0 } else { 0.0 };
    let mut state = craft_at(start, accel_jump);
    let tuning = tuning(mode, if jump { 15.0 } else { 0.0 });
    let mut max_y = start.y;
    let mut first_surface = SurfaceTag::Ground(0);
    for i in 0..steps {
        let input = HoverInput {
            jump: jump && i == 0,
            ..HoverInput::default()
        };
        let outcome = step_at(&mut state, ground, &tuning, &input);
        if i == 0 {
            first_surface = outcome.surface;
        }
        if state.pose.position.y > max_y {
            max_y = state.pose.position.y;
        }
    }
    Run {
        end: state,
        max_y,
        first_surface,
    }
}

fn fold_run(mix: &mut Mix, run: &Run) {
    run.end.pose.position.x.hash_into(mix);
    run.end.pose.position.y.hash_into(mix);
    run.end.pose.position.z.hash_into(mix);
    run.end.velocity.hash_into(mix);
    run.first_surface.hash_into(mix);
    run.max_y.hash_into(mix);
}

fn body_rule() -> FloorUnderRule {
    FloorUnderRule::from_params(FloorUnderParams {
        body_policy: FloorBodyPolicy::include_all(0.5),
        allow_lost_depth_recovery: false,
        ..FloorUnderParams::REGIA
    })
}

fn platform_world(mode: Mode, vy: f32) -> (World, BodyId) {
    let mut world = World::new(WorldDef {
        mode,
        enable_sleep: false,
        ..WorldDef::default()
    });
    let mut def = BodyDef::new(
        BodyType::Kinematic,
        Vec3::new(0.0, 1.75, 0.0),
        ShapeDef::new(Shape::cuboid(3.0, 0.25, 3.0)),
    );
    def.linear_velocity = Vec3::new(0.0, vy, 0.0);
    let id = world.create_body(&def).expect("kinematic platform");
    world.set_linear_velocity(id, Vec3::new(0.0, vy, 0.0));
    (world, id)
}

fn step_platform(
    world: &World,
    state: &mut HoverState,
    mode: Mode,
    tuning: &HoverParams,
    input: &HoverInput,
) -> HoverOutcome {
    let backend = BruteForceBodyBackend::new(world);
    let terrain = Flat(0.0);
    let ground = LayeredGround::new(&terrain, None, LayeredGroundParams::default())
        .with_floor_rule(body_rule())
        .with_bodies(&backend)
        .with_mode(mode);
    step_at(state, &ground, tuning, input)
}

fn sample_rise(world: &World, pos: Vec3, mode: Mode) -> f32 {
    let backend = BruteForceBodyBackend::new(world);
    let terrain = Flat(0.0);
    let ground = LayeredGround::new(&terrain, None, LayeredGroundParams::default())
        .with_floor_rule(body_rule())
        .with_bodies(&backend)
        .with_mode(mode);
    let floor = ground.floor_under([pos.x, pos.z], pos.y).expect("platform floor");
    assert_eq!(
        floor.kind,
        FloorKind::Body,
        "platform must win over terrain: {floor:?}"
    );
    assert_eq!(
        floor.hit_id,
        FloorHitId::Body(0),
        "first body id is the slot index"
    );
    let sample = ground.hover_sample(pos).expect("platform hover sample");
    sample.rise
}

fn run_platform(mode: Mode, vy: f32, steps: u32) -> (HoverState, f32) {
    let (mut world, id) = platform_world(mode, vy);
    let start = Vec3::new(0.0, 3.0, 0.0);
    let mut state = craft_at(start, 0.0);
    let tuning = tuning(mode, 0.0);
    let rise = sample_rise(&world, start, mode);
    for _ in 0..steps {
        step_platform(&world, &mut state, mode, &tuning, &HoverInput::default());
        let mut xf = world.transform(id);
        xf.p.y += vy * DT;
        world.set_transform(id, Transform::new(xf.p, xf.q));
        world.set_linear_velocity(id, Vec3::new(0.0, vy, 0.0));
    }
    (state, rise)
}

#[test]
fn trimesh_ramp_is_the_floor_not_the_terrain() {
    let set = build(&ramp_quad(), &[]);
    let terrain = Flat(0.0);
    let ground = LayeredGround::new(&terrain, Some(&set), LayeredGroundParams::default());
    let run = run_on(&ground, Mode::Strict, Vec3::new(0.0, 3.0, 1.0), 120, false);
    let y = run.end.pose.position.y;
    assert!(
        y > 2.2,
        "craft should ride the slope near height 2 + altitude 1, y={y}"
    );
    assert!(y < 3.6, "slope hover stayed bounded, y={y}");
    let sample = ground
        .hover_sample(run.end.pose.position)
        .expect("ramp still supported");
    assert!(
        sample.height > 1.5,
        "selected floor is the triangle, height={}",
        sample.height
    );
    assert_eq!(run.first_surface, SurfaceTag::Ground(0));
}

#[test]
fn tunnel_ceiling_stops_a_jump_only_when_the_gap_is_set() {
    let set = build(&[], &ceiling_quad(4.0));
    let terrain = Flat(0.0);
    let open = LayeredGround::new(&terrain, Some(&set), LayeredGroundParams::default());
    let capped = open.with_ceiling_gap(0.5);
    let start = Vec3::new(0.0, 1.0, 1.0);
    let jumped = run_on(&open, Mode::Strict, start, 40, true);
    let held = run_on(&capped, Mode::Strict, start, 40, true);
    assert!(
        jumped.max_y > 4.0,
        "without a gap the jump crosses the roof, max={}",
        jumped.max_y
    );
    assert!(
        held.max_y <= 3.5,
        "gap 0.5 holds the origin at or under 3.5, max={}",
        held.max_y
    );
    let sample = capped.hover_sample(start).expect("tunnel floor");
    let limit = sample.ceiling.expect("ceiling limit");
    assert_eq!(limit.to_bits(), 3.5f32.to_bits());
    let ride = run_on(&capped, Mode::Strict, start, 60, false);
    assert!(
        ride.end.pose.position.y < 2.5,
        "rides the lower floor, y={}",
        ride.end.pose.position.y
    );
}

#[test]
fn moving_platform_rise_lifts_the_craft() {
    let (moving, rise) = run_platform(Mode::Strict, 2.0, 60);
    let (still, still_rise) = run_platform(Mode::Strict, 0.0, 60);
    assert_eq!(rise.to_bits(), 2.0f32.to_bits());
    assert_eq!(still_rise.to_bits(), 0.0f32.to_bits());
    let lift = moving.pose.position.y - still.pose.position.y;
    assert!(
        lift > 1.0,
        "rising platform lifts the craft by more than 1 m (moving {} still {})",
        moving.pose.position.y,
        still.pose.position.y
    );
}

#[test]
fn surface_tags_classify_ground_hazard_and_openings() {
    let terrain = Flat(0.0);
    let hazard_set = build(&flat_quad(2.0), &[]);
    let hazard_tags = [SurfaceTag::Hazard(7), SurfaceTag::Hazard(7)];
    let hazard = LayeredGround::new(&terrain, Some(&hazard_set), LayeredGroundParams::default())
        .with_surface_tags(&hazard_tags);
    let hazard_run = run_on(&hazard, Mode::Strict, Vec3::new(0.0, 3.0, 1.0), 90, false);
    assert_eq!(hazard_run.first_surface, SurfaceTag::Hazard(7));
    assert!(
        hazard_run.end.pose.position.y > 2.2,
        "hazard still supports, y={}",
        hazard_run.end.pose.position.y
    );

    let ground_set = build(&flat_quad(2.0), &[]);
    let ground_tags = [SurfaceTag::Ground(4), SurfaceTag::Ground(4)];
    let typed = LayeredGround::new(&terrain, Some(&ground_set), LayeredGroundParams::default())
        .with_surface_tags(&ground_tags);
    let typed_run = run_on(&typed, Mode::Strict, Vec3::new(0.0, 3.0, 1.0), 30, false);
    assert_eq!(typed_run.first_surface, SurfaceTag::Ground(4));

    let hole_set = build(&flat_quad(5.0), &[]);
    let hole_tags = [SurfaceTag::Opening, SurfaceTag::Opening];
    let hole = LayeredGround::new(&terrain, Some(&hole_set), LayeredGroundParams::default())
        .with_surface_tags(&hole_tags);
    let over = Vec3::new(0.0, 6.0, 1.0);
    assert_eq!(hole.hover_surface(over), SurfaceTag::Opening);
    let support = hole
        .floor_under([over.x, over.z], over.y)
        .expect("terrain support");
    assert_ne!(
        support.y.to_bits(),
        5.0f32.to_bits(),
        "opening is not the support"
    );
    assert!(support.y < 1.0, "support is the terrain, y={}", support.y);
    let hole_run = run_on(&hole, Mode::Strict, over, 120, false);
    assert_eq!(hole_run.first_surface, SurfaceTag::Opening);
    assert!(
        hole_run.end.pose.position.y < 2.0,
        "craft settles on terrain under the opening, y={}",
        hole_run.end.pose.position.y
    );

    let void_set = build(&flat_quad(5.0), &[]);
    let void_ground = LayeredGround::new(&VoidTerrain, Some(&void_set), LayeredGroundParams::default())
        .with_surface_tags(&hole_tags);
    assert_eq!(void_ground.hover_surface(over), SurfaceTag::Opening);
    assert!(
        void_ground.hover_sample(over).is_none(),
        "deep opening is free fall"
    );
    let fall = run_on(&void_ground, Mode::Strict, over, 90, false);
    assert_eq!(fall.first_surface, SurfaceTag::Opening);
    assert!(
        fall.end.pose.position.y < 4.0,
        "craft falls through the opening instead of snapping to the deck, y={}",
        fall.end.pose.position.y
    );
}

#[test]
fn tags_change_the_fingerprint_and_round_trip_and_do_not_move_untagged_floors() {
    let set = build(&flat_quad(2.0), &[]);
    let terrain = Flat(0.0);
    let bare = LayeredGround::new(&terrain, Some(&set), LayeredGroundParams::default());
    let tags = [SurfaceTag::Ground(0), SurfaceTag::Ground(0)];
    let zeros = bare.with_surface_tags(&tags);
    let gapped =
        LayeredGround::new(&terrain, Some(&set), LayeredGroundParams::default()).with_ceiling_gap(0.5);
    let terrain_fp = 0x1111_u64;
    let historical = combine_fingerprints(terrain_fp, Some(set.fingerprint()));
    assert_eq!(bare.fingerprint(terrain_fp), historical);
    assert_eq!(
        gapped.fingerprint(terrain_fp),
        historical,
        "ceiling gap is not mixed"
    );
    assert_ne!(
        zeros.fingerprint(terrain_fp),
        historical,
        "a tag slice is mixed even when every tag is ground 0"
    );

    let bare_floor = bare.floor_under([0.0, 1.0], 3.0).expect("bare floor");
    let zero_floor = zeros.floor_under([0.0, 1.0], 3.0).expect("tagged floor");
    assert_eq!(bare_floor.y.to_bits(), zero_floor.y.to_bits());
    assert_eq!(bare_floor.normal[0].to_bits(), zero_floor.normal[0].to_bits());
    assert_eq!(bare_floor.normal[1].to_bits(), zero_floor.normal[1].to_bits());
    assert_eq!(bare_floor.normal[2].to_bits(), zero_floor.normal[2].to_bits());

    let start = Vec3::new(0.0, 3.0, 1.0);
    let a = run_on(&bare, Mode::Strict, start, 8, false);
    let b = run_on(&zeros, Mode::Strict, start, 8, false);
    assert_eq!(a.end.pose.position.y.to_bits(), b.end.pose.position.y.to_bits());
    assert_eq!(a.end.velocity.x.to_bits(), b.end.velocity.x.to_bits());
    assert_eq!(a.end.velocity.y.to_bits(), b.end.velocity.y.to_bits());
    assert_eq!(a.end.velocity.z.to_bits(), b.end.velocity.z.to_bits());

    for tag in [
        SurfaceTag::Ground(0),
        SurfaceTag::Ground(4),
        SurfaceTag::Hazard(7),
        SurfaceTag::Opening,
    ] {
        let bytes = state::snapshot(&tag, 3).expect("save tag");
        let (tick, back) = state::restore::<SurfaceTag>(&bytes).expect("load tag");
        assert_eq!(tick, 3);
        assert_eq!(back, tag);
    }
    let motion = regia_phys_core::query::floor::FloorMotion {
        linear: [1.0, 2.0, 3.0],
        tag: SurfaceTag::Hazard(9),
    };
    let bytes = state::snapshot(&motion, 4).expect("save motion");
    let (tick, back) =
        state::restore::<regia_phys_core::query::floor::FloorMotion>(&bytes).expect("load motion");
    assert_eq!(tick, 4);
    assert_eq!(back.linear[0].to_bits(), motion.linear[0].to_bits());
    assert_eq!(back.linear[1].to_bits(), motion.linear[1].to_bits());
    assert_eq!(back.linear[2].to_bits(), motion.linear[2].to_bits());
    assert_eq!(back.tag, motion.tag);
}

/// Strict and Fast share one hash. Locked on x86_64; aarch64 must print the same bits.
const LAYERED_HOVER_HASH: u64 = 0xfad5_a603_7239_de4d;

#[test]
fn layered_hover_strict_matches_fast() {
    let hash = scene_hash(Mode::Strict);
    let fast = scene_hash(Mode::Fast);
    assert_eq!(hash, fast, "PLATFORM LEGS: hover_layered_trimesh 0x{hash:016x}");
    assert_eq!(
        hash, LAYERED_HOVER_HASH,
        "PLATFORM LEGS: hover_layered_trimesh 0x{hash:016x}"
    );
}

fn scene_hash(mode: Mode) -> u64 {
    let mut mix = Mix::new(0x484F_5654);
    let ramp_set = build(&ramp_quad(), &[]);
    let terrain = Flat(0.0);
    let ramp = LayeredGround::new(&terrain, Some(&ramp_set), LayeredGroundParams::default());
    fold_run(
        &mut mix,
        &run_on(&ramp, mode, Vec3::new(0.0, 3.0, 1.0), 48, false),
    );

    let roof = build(&[], &ceiling_quad(4.0));
    let capped =
        LayeredGround::new(&terrain, Some(&roof), LayeredGroundParams::default()).with_ceiling_gap(0.5);
    fold_run(
        &mut mix,
        &run_on(&capped, mode, Vec3::new(0.0, 1.0, 1.0), 40, true),
    );

    let (platform, rise) = run_platform(mode, 2.0, 48);
    platform.pose.position.x.hash_into(&mut mix);
    platform.pose.position.y.hash_into(&mut mix);
    platform.pose.position.z.hash_into(&mut mix);
    platform.velocity.hash_into(&mut mix);
    rise.hash_into(&mut mix);

    let hazard_set = build(&flat_quad(2.0), &[]);
    let tags = [SurfaceTag::Hazard(7), SurfaceTag::Hazard(7)];
    let hazard = LayeredGround::new(&terrain, Some(&hazard_set), LayeredGroundParams::default())
        .with_surface_tags(&tags);
    fold_run(
        &mut mix,
        &run_on(&hazard, mode, Vec3::new(0.0, 3.0, 1.0), 24, false),
    );
    mix.finish()
}
