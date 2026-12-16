// SPDX-License-Identifier: MPL-2.0
//! Physics v2 acceptance repros: the physics failures reported by the two games built on Regia,
//! rebuilt as synthetic scenarios on geometry made in the test (heightfields, shafts, tunnel and
//! cave meshes, ledges, walls, creases). No game data is loaded.
//!
//! Every test names its source item in its doc comment: `Partner A Pn`, `Partner B #n`, or a rigid-body
//! quality bar (`RB-n`). Bodies are driven with fixed inputs at 60 Hz and the test asserts the
//! correct outcome. A test that fails on the current rapier-backed facade is `#[ignore]`d with
//! the physics v2 work item that fixes it; `cargo test -p regia_physics --test phys2_repros --
//! --include-ignored` shows the current state of all of them. A test that already passes stays
//! live, so the scenario keeps guarding the facade while the solver underneath is replaced.
//!
//! No test reads the wall clock or sleeps.

use std::time::Duration;

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::{Quat, Vec3};
use regia_detsim::broadphase::{BroadBody, FloorRule};
use regia_detsim::contact::{ContactBody, ContactConfig, Ram, resolve_all_n2};
use regia_ecs::ecs::message::{Message, MessageCursor, Messages};
use regia_ecs::prelude::Entity;
use regia_physics::{
    ActiveEvents, CharacterBody, CharacterMove, Collider, ColliderShape, CollisionStarted, FloorMap, Joint,
    JointKind, JointNoContacts, LockedAxes, PhysicsPlugin, PhysicsPose, PhysicsSettings, PhysicsWorld,
    QueryFilter, RigidBody, ShapeAxis, TriggerEnter, Velocity, WorldQueries, move_character,
};
use regia_scene::Transform;

/// The fixed step (s).
const DT: f32 = 1.0 / 60.0;
/// Gravity magnitude (m/s²), the facade default.
const G: f32 = 9.81;
/// The Partner A P3 bar: no collision response may move a body this far in one tick (m).
const MAX_TICK_MOVE: f32 = 1.0;

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

/// A physics app stepping at 60 Hz, one fixed step per update.
fn physics_app() -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed).add_plugins(PhysicsPlugin);
    app
}

/// A physics app with these settings in place of the defaults.
fn physics_app_with(settings: PhysicsSettings) -> App {
    let mut app = physics_app();
    app.insert_resource(settings);
    app
}

/// Settings with gravity off.
fn zero_gravity() -> PhysicsSettings {
    PhysicsSettings {
        gravity: Vec3::ZERO,
        ..PhysicsSettings::default()
    }
}

fn steps(app: &mut App, count: usize) {
    for _ in 0..count {
        app.update();
    }
}

/// Runs a few updates so newly spawned bodies and colliders reach the rapier world and its
/// query structures.
fn settle(app: &mut App) {
    steps(app, 3);
}

/// The body's position after the last fixed step (the interpolated `Transform` may lag it).
fn position_of(app: &App, entity: Entity) -> Vec3 {
    if let Some(pose) = app.world().get::<PhysicsPose>(entity) {
        return pose.translation;
    }
    app.world()
        .get::<Transform>(entity)
        .map(|t| t.translation)
        .unwrap_or(Vec3::NAN)
}

/// The body's rotation after the last fixed step.
fn rotation_of(app: &App, entity: Entity) -> Quat {
    if let Some(pose) = app.world().get::<PhysicsPose>(entity) {
        return pose.rotation;
    }
    app.world()
        .get::<Transform>(entity)
        .map(|t| t.rotation)
        .unwrap_or(Quat::IDENTITY)
}

fn velocity_of(app: &App, entity: Entity) -> Velocity {
    app.world().get::<Velocity>(entity).cloned().unwrap_or_default()
}

fn set_velocity(app: &mut App, entity: Entity, linear: Vec3, angular: Vec3) {
    if let Some(mut velocity) = app.world_mut().get_mut::<Velocity>(entity) {
        *velocity = Velocity { linear, angular };
    }
}

/// Reads every new message of type `M` since the cursor.
fn read_new<M: Message + Clone>(app: &App, cursor: &mut MessageCursor<M>) -> Vec<M> {
    cursor
        .read(app.world().resource::<Messages<M>>())
        .cloned()
        .collect()
}

fn queries(app: &App) -> WorldQueries<'_> {
    WorldQueries {
        world: app.world().resource::<PhysicsWorld>(),
        layers: None,
    }
}

/// A static collider at `translation` rotated by `rotation`.
fn spawn_static(app: &mut App, translation: Vec3, rotation: Quat, shape: ColliderShape) -> Entity {
    app.world_mut()
        .spawn((
            Transform {
                translation,
                rotation,
                ..Transform::IDENTITY
            },
            RigidBody::static_body(),
            Collider {
                shape,
                friction: 0.8,
                ..Collider::default()
            },
        ))
        .id()
}

/// A static axis-aligned box with this centre and half extents.
fn static_box(app: &mut App, centre: Vec3, half: Vec3) -> Entity {
    spawn_static(
        app,
        centre,
        Quat::IDENTITY,
        ColliderShape::Box { half_extents: half },
    )
}

/// A wide static ground plate whose top is at `top`.
fn ground_plate(app: &mut App, top: f32) -> Entity {
    static_box(app, Vec3::new(0.0, top - 0.5, 0.0), Vec3::new(60.0, 0.5, 60.0))
}

/// A dynamic body with this shape, density and friction, starting at rest.
fn dynamic(app: &mut App, translation: Vec3, body: RigidBody, collider: Collider) -> Entity {
    app.world_mut()
        .spawn((
            Transform::from_translation(translation),
            body,
            collider,
            Velocity::default(),
        ))
        .id()
}

fn sphere_collider(radius: f32, density: f32) -> Collider {
    Collider {
        shape: ColliderShape::Sphere { radius },
        density,
        friction: 0.6,
        ..Collider::default()
    }
}

fn box_collider(half: Vec3, density: f32) -> Collider {
    Collider {
        shape: ColliderShape::Box { half_extents: half },
        density,
        friction: 0.6,
        ..Collider::default()
    }
}

fn upright_capsule(half_height: f32, radius: f32, density: f32) -> Collider {
    Collider {
        shape: ColliderShape::Capsule {
            half_height,
            radius,
            axis: ShapeAxis::Y,
        },
        density,
        friction: 0.6,
        ..Collider::default()
    }
}

/// Two representable crossings of the sensor surface must each deliver an enter and an exit.
#[test]
fn a_sensor_reports_each_shallow_reentry() {
    let mut app = physics_app_with(zero_gravity());
    let sensor = app
        .world_mut()
        .spawn((
            Transform::IDENTITY,
            RigidBody::static_body(),
            Collider {
                sensor: true,
                active_events: ActiveEvents::ALL,
                ..sphere_collider(1.0, 1.0)
            },
        ))
        .id();
    let visitor = dynamic(
        &mut app,
        Vec3::X * 2.0,
        RigidBody::dynamic(),
        sphere_collider(0.25, 1.0),
    );
    settle(&mut app);
    let mut enters = MessageCursor::<TriggerEnter>::default();
    let mut exits = MessageCursor::<regia_physics::TriggerExit>::default();
    let tangent = 1.25_f32;
    let inside = tangent.next_down();
    let outside = tangent.next_up();
    for (x, enter, exit) in [
        (inside, 1, 0),
        (inside, 0, 0),
        (outside, 0, 1),
        (inside, 1, 0),
        (outside, 0, 1),
    ] {
        app.world_mut()
            .entity_mut(visitor)
            .insert((Transform::from_translation(Vec3::X * x), regia_physics::Teleport));
        app.update();
        let started = read_new(&app, &mut enters);
        let ended = read_new(&app, &mut exits);
        assert_eq!((started.len(), ended.len()), (enter, exit), "x={x:?}");
        for (trigger, other) in started
            .iter()
            .map(|e| (e.trigger, e.other))
            .chain(ended.iter().map(|e| (e.trigger, e.other)))
        {
            assert_eq!((trigger, other), (sensor, visitor));
        }
    }
}

/// Kinetic energy of a body from its velocity and mass (rotational energy left out: every
/// body this is used on starts without spin and the check is about the linear exchange).
fn linear_ke(mass: f32, velocity: Vec3) -> f32 {
    0.5 * mass * velocity.length_squared()
}

/// A triangle mesh built quad by quad.
#[derive(Default)]
struct Mesh {
    vertices: Vec<Vec3>,
    indices: Vec<[u32; 3]>,
}

impl Mesh {
    /// Adds the quad `a b c d` (two triangles, in order around its edge).
    fn quad(&mut self, a: Vec3, b: Vec3, c: Vec3, d: Vec3) {
        let base = self.vertices.len() as u32;
        self.vertices.extend([a, b, c, d]);
        self.indices.push([base, base + 1, base + 2]);
        self.indices.push([base, base + 2, base + 3]);
    }

    /// Adds a horizontal quad over `x0..x1`, `z0..z1` at height `y`.
    fn floor(&mut self, x0: f32, x1: f32, z0: f32, z1: f32, y: f32) {
        self.quad(
            Vec3::new(x0, y, z0),
            Vec3::new(x0, y, z1),
            Vec3::new(x1, y, z1),
            Vec3::new(x1, y, z0),
        );
    }

    /// Spawns the mesh as one static collider at the origin.
    fn spawn(self, app: &mut App) -> Entity {
        spawn_static(
            app,
            Vec3::ZERO,
            Quat::IDENTITY,
            ColliderShape::TriMesh {
                vertices: self.vertices,
                indices: self.indices,
            },
        )
    }
}

/// A square heightfield on the engine terrain's sample spacing (`size / (n - 1)`), centred on
/// `centre` in XZ, with each sample's height given in world metres by `height(x, z)`. A NaN
/// sample removes every cell touching it (a hole).
struct Heightfield {
    centre: Vec3,
    size: f32,
    n: usize,
    heights: Vec<f32>,
}

impl Heightfield {
    fn new(centre: Vec3, size: f32, n: usize, height: impl Fn(f32, f32) -> f32) -> Self {
        let spacing = size / (n - 1) as f32;
        let mut heights = vec![0.0; n * n];
        for col in 0..n {
            for row in 0..n {
                let x = centre.x - 0.5 * size + col as f32 * spacing;
                let z = centre.z - 0.5 * size + row as f32 * spacing;
                heights[row + col * n] = height(x, z) - centre.y;
            }
        }
        Self {
            centre,
            size,
            n,
            heights,
        }
    }

    fn spawn(&self, app: &mut App) -> Entity {
        spawn_static(
            app,
            self.centre,
            Quat::IDENTITY,
            ColliderShape::HeightField {
                nx: self.n,
                nz: self.n,
                heights: self.heights.clone(),
                scale: Vec3::new(self.size, 1.0, self.size),
            },
        )
    }
}

// ---------------------------------------------------------------------------
// Character (kinematic mover) harness
// ---------------------------------------------------------------------------

/// Capsule radius of the walking character (m).
const RADIUS: f32 = 0.4;
/// Capsule half height of the walking character, cylinder part only (m).
const HALF_HEIGHT: f32 = 0.5;
/// Centre height of the character standing on a floor at y = 0 (with the controller's skin).
const REST_Y: f32 = HALF_HEIGHT + RADIUS + 0.02;

/// A walking character: a position and a vertical speed the test integrates under gravity,
/// moved each tick by the facade's collide-and-slide controller.
struct Walker {
    pos: Vec3,
    vy: f32,
    step_height: f32,
    snap: f32,
}

impl Walker {
    fn new(pos: Vec3) -> Self {
        Self {
            pos,
            vy: 0.0,
            step_height: 0.35,
            snap: 0.3,
        }
    }

    /// One tick at horizontal velocity `drive` (m/s). Returns the controller result; `pos`
    /// moves by its translation.
    fn tick(&mut self, app: &mut App, drive: Vec3) -> CharacterMove {
        self.vy -= G * DT;
        let desired = Vec3::new(drive.x * DT, self.vy * DT, drive.z * DT);
        let result = {
            let mut physics = app.world_mut().resource_mut::<PhysicsWorld>();
            move_character(
                &mut physics,
                &CharacterBody::default(),
                RADIUS,
                HALF_HEIGHT,
                (self.pos, Quat::IDENTITY),
                desired,
                50.0_f32.to_radians(),
                self.step_height,
                self.snap,
                None,
                DT,
                DT,
            )
        };
        self.pos += result.translation;
        if result.grounded && self.vy < 0.0 {
            self.vy = 0.0;
        }
        if result.ceiling_hit && self.vy > 0.0 {
            self.vy = 0.0;
        }
        result
    }

    /// Height of the top of the capsule.
    fn top(&self) -> f32 {
        self.pos.y + HALF_HEIGHT + RADIUS
    }
}

/// Per-tick movement record of a driven body: the largest single-tick move and the largest
/// horizontal speed implied by position deltas (how a host's telemetry reads speed).
#[derive(Default, Debug)]
struct MoveTrace {
    worst_move: f32,
    worst_move_tick: usize,
    worst_xz_speed: f32,
}

impl MoveTrace {
    fn record(&mut self, tick: usize, before: Vec3, after: Vec3) {
        let delta = after - before;
        let length = delta.length();
        if length > self.worst_move {
            self.worst_move = length;
            self.worst_move_tick = tick;
        }
        let xz = Vec3::new(delta.x, 0.0, delta.z).length() / DT;
        self.worst_xz_speed = self.worst_xz_speed.max(xz);
    }
}

// ---------------------------------------------------------------------------
// Shared scenes
// ---------------------------------------------------------------------------

/// Half width of the square shaft (m).
const SHAFT_HALF: f32 = 6.0;
/// Height of the shaft floor (m).
const SHAFT_FLOOR_Y: f32 = -92.0;
/// Height of the kill plane across the shaft (m).
const KILL_Y: f32 = -30.0;

/// The shaft scene's entities.
struct ShaftScene {
    shaft: Entity,
    kill: Entity,
}

/// Flat ground at y = 0 (a 96 m heightfield, 2 m samples) with a hole over `|x|, |z| < 6`, a
/// mesh shaft under the hole whose walls run from y = 0 down to its floor at
/// [`SHAFT_FLOOR_Y`], and a kill-plane sensor across the shaft at [`KILL_Y`].
fn shaft_scene(app: &mut App) -> ShaftScene {
    // Samples sit every 2 m, so NaN on |x|, |z| < 5 removes exactly the cells over [-6, 6]².
    let terrain = Heightfield::new(Vec3::ZERO, 96.0, 49, |x, z| {
        if x.abs() < 5.0 && z.abs() < 5.0 {
            f32::NAN
        } else {
            0.0
        }
    });
    terrain.spawn(app);
    let (h, top, bottom) = (SHAFT_HALF, 0.0, SHAFT_FLOOR_Y);
    let mut mesh = Mesh::default();
    mesh.quad(
        Vec3::new(-h, top, -h),
        Vec3::new(-h, bottom, -h),
        Vec3::new(-h, bottom, h),
        Vec3::new(-h, top, h),
    );
    mesh.quad(
        Vec3::new(h, top, -h),
        Vec3::new(h, top, h),
        Vec3::new(h, bottom, h),
        Vec3::new(h, bottom, -h),
    );
    mesh.quad(
        Vec3::new(-h, top, -h),
        Vec3::new(h, top, -h),
        Vec3::new(h, bottom, -h),
        Vec3::new(-h, bottom, -h),
    );
    mesh.quad(
        Vec3::new(-h, top, h),
        Vec3::new(-h, bottom, h),
        Vec3::new(h, bottom, h),
        Vec3::new(h, top, h),
    );
    mesh.floor(-h, h, -h, h, bottom);
    let shaft = mesh.spawn(app);
    let kill = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, KILL_Y, 0.0)),
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(h, 0.05, h),
                },
                sensor: true,
                active_events: ActiveEvents {
                    collision: true,
                    contact_force: false,
                },
                ..Collider::default()
            },
        ))
        .id();
    ShaftScene { shaft, kill }
}

/// Top of the rock block in the floor scene (m).
const ROCK_TOP: f32 = 2.0;
/// Height of the ledge quad in the floor scene (m).
const LEDGE_Y: f32 = 3.0;

/// The shaft scene plus a rock (a static box centred at x = 16, top at [`ROCK_TOP`]) and a
/// ledge (a one-sided mesh quad over x ∈ [-19, -13], z ∈ [-3, 3] at [`LEDGE_Y`]).
fn floor_scene(app: &mut App) -> ShaftScene {
    let scene = shaft_scene(app);
    static_box(
        app,
        Vec3::new(16.0, ROCK_TOP * 0.5, 0.0),
        Vec3::new(2.0, ROCK_TOP * 0.5, 2.0),
    );
    let mut ledge = Mesh::default();
    ledge.floor(-19.0, -13.0, -3.0, 3.0, LEDGE_Y);
    ledge.spawn(app);
    scene
}

/// Floor probes for [`floor_scene`]: `(x, probe y, z, true floor y)`.
const FLOOR_PROBES: [(f32, f32, f32, f32); 8] = [
    (30.0, 20.0, 30.0, 0.0),
    (16.0, 10.0, 0.0, ROCK_TOP),
    (16.0, 10.0, 1.5, ROCK_TOP),
    (-16.0, 10.0, 0.0, LEDGE_Y),
    (-16.0, 1.5, 0.0, 0.0),
    (0.0, 10.0, 0.0, SHAFT_FLOOR_Y),
    (2.0, KILL_Y - 1.0, 2.0, SHAFT_FLOOR_Y),
    (5.5, 10.0, 0.0, SHAFT_FLOOR_Y),
];

/// Floor under `(x, z)` below `probe_y` by a downward ray against the collision world.
fn floor_by_ray(app: &App, x: f32, probe_y: f32, z: f32) -> Option<f32> {
    queries(app)
        .raycast(
            Vec3::new(x, probe_y, z),
            Vec3::NEG_Y,
            500.0,
            QueryFilter::new().exclude_sensors(),
        )
        .map(|hit| hit.point.y)
}

/// Floor under `(x, z)` below `probe_y` by a downward 5 cm sphere cast.
fn floor_by_sphere_cast(app: &App, x: f32, probe_y: f32, z: f32) -> Option<f32> {
    let radius = 0.05;
    queries(app)
        .shapecast(
            &ColliderShape::Sphere { radius },
            Transform::from_translation(Vec3::new(x, probe_y, z)),
            Vec3::NEG_Y,
            500.0,
            QueryFilter::new().exclude_sensors(),
        )
        .map(|hit| probe_y - hit.time_of_impact - radius)
}

// ---------------------------------------------------------------------------
// Partner A P1: shaft eject
// ---------------------------------------------------------------------------

/// Partner A P1 (immortal pilot in the shaft): a pilot ejected over the shaft falls through the
/// terrain hole, crosses the kill plane (the sensor reports the contact) and comes to rest on
/// the true shaft floor, not held at the kill plane by another floor answer.
#[test]
fn partner_a_p1_ejected_body_crosses_the_kill_plane_and_lands_on_the_shaft_floor() {
    let mut app = physics_app();
    let scene = shaft_scene(&mut app);
    settle(&mut app);
    let pilot = dynamic(
        &mut app,
        Vec3::new(0.5, 2.0, -0.5),
        // Rotation locked like a pilot body, so its resting height is the upright capsule's.
        RigidBody {
            ccd: true,
            locked_axes: LockedAxes {
                rotation_x: true,
                rotation_y: true,
                rotation_z: true,
                ..LockedAxes::FREE
            },
            ..RigidBody::dynamic()
        },
        upright_capsule(HALF_HEIGHT, RADIUS, 1000.0),
    );
    let mut enter = MessageCursor::<TriggerEnter>::default();
    let mut killed = false;
    for _ in 0..600 {
        app.update();
        killed |= read_new(&app, &mut enter)
            .iter()
            .any(|e| e.trigger == scene.kill && e.other == pilot);
    }
    assert!(killed, "the kill plane reported the falling body");
    let y = position_of(&app, pilot).y;
    let resting = SHAFT_FLOOR_Y + HALF_HEIGHT + RADIUS;
    assert!(
        (y - resting).abs() < 0.1,
        "the body rests on the shaft floor: y {y}, expected {resting}"
    );
}

/// Partner A P1 with the kinematic mover: a character stepped off over the shaft is never reported
/// grounded until it stands on the shaft floor mesh.
#[test]
fn partner_a_p1_character_falls_down_the_shaft_onto_its_floor() {
    let mut app = physics_app();
    let scene = shaft_scene(&mut app);
    settle(&mut app);
    let mut walker = Walker::new(Vec3::new(1.0, 2.0, 1.0));
    let mut last = None;
    for tick in 0..600 {
        let result = walker.tick(&mut app, Vec3::ZERO);
        if result.grounded {
            assert!(
                walker.pos.y < SHAFT_FLOOR_Y + 2.0,
                "tick {tick}: grounded at y {} above the shaft floor",
                walker.pos.y
            );
        }
        last = Some(result);
    }
    let last = last.expect("ticks ran");
    assert!(last.grounded, "standing on the shaft floor");
    assert_eq!(last.ground_entity, scene.shaft);
    assert!(
        (walker.pos.y - (SHAFT_FLOOR_Y + REST_Y)).abs() < 0.1,
        "at the shaft floor: y {}",
        walker.pos.y
    );
}

// ---------------------------------------------------------------------------
// Partner A P2: one floor answer
// ---------------------------------------------------------------------------

/// Partner A P2 (floor queries disagree), collision-world queries: a downward ray and a downward
/// sphere cast give the same floor at the same XZ and probe height, over open ground, a rock, a
/// ledge (from above and from under it) and down the shaft (from above and from under the kill
/// plane).
#[test]
fn partner_a_p2_ray_and_sphere_cast_agree_on_the_floor() {
    let mut app = physics_app();
    floor_scene(&mut app);
    settle(&mut app);
    for (x, probe_y, z, floor) in FLOOR_PROBES {
        let ray = floor_by_ray(&app, x, probe_y, z);
        let cast = floor_by_sphere_cast(&app, x, probe_y, z);
        let ok = |v: Option<f32>| v.is_some_and(|y| (y - floor).abs() < 0.02);
        assert!(
            ok(ray) && ok(cast),
            "at ({x}, {probe_y}, {z}) floor {floor}: ray {ray:?}, sphere cast {cast:?}"
        );
    }
}

/// Partner A P2 (floor queries disagree), every floor source: the floor source a system reaches
/// for without a physics world must give the same floor as the collision world at the same XZ
/// and probe height. A height-only terrain sampler cannot: it answers the heightfield alone
/// (`None` in the shaft hole, the bare ground under the rock and the ledge) and takes no probe
/// height, so it cannot give both the ledge and the ground under it at one XZ. The floor map
/// ([`PhysicsWorld::floor_map`]) is the floor-under-XZ-at-Y source: an owned copy of the static
/// collision geometry, queried here after the world is borrowed and released.
#[test]
fn partner_a_p2_every_floor_source_gives_one_answer() {
    let mut app = physics_app();
    floor_scene(&mut app);
    settle(&mut app);
    let floors: FloorMap = app.world().resource::<PhysicsWorld>().floor_map();
    let mut wrong = Vec::new();
    for (x, probe_y, z, floor) in FLOOR_PROBES {
        let ray = floor_by_ray(&app, x, probe_y, z);
        let mapped = floors.floor_under(x, probe_y, z);
        let agrees = matches!((ray, mapped), (Some(a), Some(b)) if (a - floor).abs() < 0.02 && (b - floor).abs() < 0.02);
        if !agrees {
            wrong.push((x, probe_y, z, floor, ray, mapped));
        }
    }
    assert!(
        wrong.is_empty(),
        "floor sources disagree at (x, probe y, z, floor, ray, floor map): {wrong:?}"
    );
}

// ---------------------------------------------------------------------------
// Partner A P3 / P4: slide, not snap
// ---------------------------------------------------------------------------

/// Partner A P3 and P4 (teleport snaps, speed spikes), kinematic mover: a character driven at
/// 6 m/s through a step up, a step down, along a wall it meets at an angle, into an inside
/// corner and off a 2.5 m ledge never moves more than 1 m in a tick, and its position-delta
/// speed on XZ never exceeds the drive speed by more than 10 %.
#[test]
fn partner_a_p3_p4_character_course_never_snaps() {
    let mut app = physics_app();
    ground_plate(&mut app, 0.0);
    // Step up 0.3 m at x = 4, back down at x = 10.
    static_box(&mut app, Vec3::new(7.0, 0.15, 0.0), Vec3::new(3.0, 0.15, 4.0));
    // A raised deck over x ∈ [12, 20], z ∈ [-12, -4] with its top at 2.5 m, and a wall along
    // z = 6 that the second leg meets at 30°.
    static_box(&mut app, Vec3::new(16.0, 1.25, -8.0), Vec3::new(4.0, 1.25, 4.0));
    static_box(&mut app, Vec3::new(10.0, 1.5, 6.5), Vec3::new(14.0, 1.5, 0.5));
    // An inside corner at x = 24 closing the wall leg.
    static_box(&mut app, Vec3::new(24.5, 1.5, 2.0), Vec3::new(0.5, 1.5, 4.0));
    settle(&mut app);

    let speed = 6.0;
    let mut trace = MoveTrace::default();
    let mut walker = Walker::new(Vec3::new(0.0, REST_Y, 0.0));
    let mut tick = 0;
    let mut leg = |app: &mut App, walker: &mut Walker, drive: Vec3, count: usize, trace: &mut MoveTrace| {
        for _ in 0..count {
            let before = walker.pos;
            walker.tick(app, drive);
            trace.record(tick, before, walker.pos);
            tick += 1;
        }
    };
    // Leg 1: +x over the step, 2 s.
    leg(&mut app, &mut walker, Vec3::new(speed, 0.0, 0.0), 120, &mut trace);
    // Leg 2: 30° off +x toward the z = 6 wall, slide along it into the corner, 4 s.
    let angled = Vec3::new(30f32.to_radians().cos(), 0.0, 30f32.to_radians().sin()) * speed;
    leg(&mut app, &mut walker, angled, 240, &mut trace);
    // Leg 3: a second character starts on the 2.5 m deck and walks off its +z edge.
    let mut on_deck = Walker::new(Vec3::new(16.0, 2.5 + REST_Y, -8.0));
    for _ in 0..120 {
        let before = on_deck.pos;
        on_deck.tick(&mut app, Vec3::new(0.0, 0.0, speed));
        trace.record(tick, before, on_deck.pos);
        tick += 1;
    }
    assert!(
        trace.worst_move <= MAX_TICK_MOVE,
        "largest single-tick move {} m at tick {} (bar {MAX_TICK_MOVE} m)",
        trace.worst_move,
        trace.worst_move_tick
    );
    assert!(
        trace.worst_xz_speed <= speed * 1.1,
        "position-delta XZ speed peaked at {} m/s (drive {speed} m/s)",
        trace.worst_xz_speed
    );
    assert!(
        (on_deck.pos.y - REST_Y).abs() < 0.1,
        "walked off the deck onto the ground: y {}",
        on_deck.pos.y
    );
}

/// Partner A P3 (push-out snaps): a character starting 0.3 m inside a wall and driven along it is
/// eased out, never thrown more than 1 m in one tick.
#[test]
fn partner_a_p3_character_spawned_in_a_wall_is_not_thrown() {
    let mut app = physics_app();
    ground_plate(&mut app, 0.0);
    static_box(&mut app, Vec3::new(0.0, 1.5, 1.0), Vec3::new(10.0, 1.5, 0.5));
    settle(&mut app);
    // The wall face is at z = 0.5; the capsule reaches 0.3 m past it.
    let mut walker = Walker::new(Vec3::new(-5.0, REST_Y, 0.5 - RADIUS + 0.3));
    let mut trace = MoveTrace::default();
    for tick in 0..120 {
        let before = walker.pos;
        walker.tick(&mut app, Vec3::new(4.0, 0.0, 0.0));
        trace.record(tick, before, walker.pos);
    }
    assert!(
        trace.worst_move <= MAX_TICK_MOVE,
        "largest single-tick move {} m at tick {}",
        trace.worst_move,
        trace.worst_move_tick
    );
}

/// Partner A P3 and P4, dynamic bodies: a hull (dynamic box) whose drive sets its velocity every
/// tick, pushed into a wall at 45° and then started 0.4 m deep inside a second wall, never
/// moves more than 1 m in a tick and never shows a position-delta speed above 1.5× its drive.
#[test]
fn partner_a_p3_p4_dynamic_hull_never_snaps() {
    let mut app = physics_app();
    ground_plate(&mut app, 0.0);
    static_box(&mut app, Vec3::new(0.0, 2.0, 4.0), Vec3::new(30.0, 2.0, 0.5));
    static_box(&mut app, Vec3::new(0.0, 2.0, -20.0), Vec3::new(30.0, 2.0, 0.5));
    let half = Vec3::new(1.5, 0.6, 1.0);
    let hull = dynamic(
        &mut app,
        Vec3::new(-10.0, 0.6, 0.0),
        RigidBody::dynamic(),
        box_collider(half, 300.0),
    );
    // Starts with its -z face 0.4 m inside the wall whose +z face is at z = -19.5.
    let buried = dynamic(
        &mut app,
        Vec3::new(-10.0, 0.6, -19.5 + half.z - 0.4),
        RigidBody::dynamic(),
        box_collider(half, 300.0),
    );
    settle(&mut app);
    let speed = 8.0;
    let drive = Vec3::new(1.0, 0.0, 1.0).normalize() * speed;
    let mut trace = MoveTrace::default();
    let mut buried_trace = MoveTrace::default();
    for tick in 0..240 {
        let (a, b) = (position_of(&app, hull), position_of(&app, buried));
        let vy = velocity_of(&app, hull).linear.y;
        set_velocity(&mut app, hull, Vec3::new(drive.x, vy, drive.z), Vec3::ZERO);
        app.update();
        trace.record(tick, a, position_of(&app, hull));
        buried_trace.record(tick, b, position_of(&app, buried));
    }
    assert!(
        trace.worst_move <= MAX_TICK_MOVE && trace.worst_xz_speed <= speed * 1.5,
        "driven hull: {trace:?}"
    );
    assert!(
        buried_trace.worst_move <= MAX_TICK_MOVE && buried_trace.worst_xz_speed <= speed * 1.5,
        "buried hull pushed out: {buried_trace:?}"
    );
}

// ---------------------------------------------------------------------------
// Partner A P5: tunnels (mesh ceiling, mouth, ramp)
// ---------------------------------------------------------------------------

/// Tunnel floor height at `x` (m): 0 to x = 10, a ramp up to 2.5 m at x = 20, then flat.
fn tunnel_floor(x: f32) -> f32 {
    (((x - 10.0) / 10.0).clamp(0.0, 1.0)) * 2.5
}
/// Tunnel clear height, floor to ceiling (m).
const TUNNEL_HEIGHT: f32 = 3.0;
/// Tunnel half width (m).
const TUNNEL_HALF: f32 = 2.0;

/// A hill (heightfield, flat at 0 for x < 0, rising to 6 m at x = 3) with a tunnel mouth cut
/// into it, and a mesh tunnel running +x from an apron at x = -1 (level with the ground: the
/// mouth seam) to x = 40: floor, ramp, walls and a ceiling [`TUNNEL_HEIGHT`] above the floor.
fn tunnel_scene(app: &mut App) -> Entity {
    let hill = Heightfield::new(Vec3::new(0.0, 0.0, 0.0), 80.0, 81, |x, z| {
        if (0.0..=2.0).contains(&x) && z.abs() <= 1.0 {
            f32::NAN
        } else {
            (x / 3.0).clamp(0.0, 1.0) * 6.0
        }
    });
    hill.spawn(app);
    let mut mesh = Mesh::default();
    let w = TUNNEL_HALF;
    let xs: [f32; 4] = [-1.0, 10.0, 20.0, 40.0];
    for pair in xs.windows(2) {
        let (x0, x1) = (pair[0], pair[1]);
        let (f0, f1) = (tunnel_floor(x0.max(0.0)), tunnel_floor(x1));
        let (c0, c1) = (f0 + TUNNEL_HEIGHT, f1 + TUNNEL_HEIGHT);
        // Floor.
        mesh.quad(
            Vec3::new(x0, f0, -w),
            Vec3::new(x0, f0, w),
            Vec3::new(x1, f1, w),
            Vec3::new(x1, f1, -w),
        );
        // Ceiling (from x = 0 on: the apron is open sky).
        if x1 > 0.0 {
            let xc = x0.max(0.0);
            let fc = tunnel_floor(xc) + TUNNEL_HEIGHT;
            mesh.quad(
                Vec3::new(xc, fc, -w),
                Vec3::new(x1, c1, -w),
                Vec3::new(x1, c1, w),
                Vec3::new(xc, fc, w),
            );
        }
        // Walls.
        mesh.quad(
            Vec3::new(x0, f0, -w),
            Vec3::new(x1, f1, -w),
            Vec3::new(x1, c1, -w),
            Vec3::new(x0, c0, -w),
        );
        mesh.quad(
            Vec3::new(x0, f0, w),
            Vec3::new(x0, c0, w),
            Vec3::new(x1, c1, w),
            Vec3::new(x1, f1, w),
        );
    }
    mesh.spawn(app)
}

/// Partner A P5 (tunnels are janky), walking: a character walks from open ground through the
/// tunnel mouth seam, along the tunnel floor and up the ramp. It stays grounded, never moves
/// more than 1 m in a tick, never stalls, ends on the upper floor, and its head never rises
/// above the ceiling.
#[test]
fn partner_a_p5_character_walks_through_the_tunnel_mouth_and_up_the_ramp() {
    let mut app = physics_app();
    tunnel_scene(&mut app);
    settle(&mut app);
    let speed = 4.0;
    let mut walker = Walker::new(Vec3::new(-8.0, REST_Y, 0.0));
    let mut trace = MoveTrace::default();
    let mut airborne_ticks = 0;
    // 9.5 s at 4 m/s from x = -8 is 38 m of drive; the bar below asks for 33 m.
    for tick in 0..570 {
        let before = walker.pos;
        let result = walker.tick(&mut app, Vec3::new(speed, 0.0, 0.0));
        trace.record(tick, before, walker.pos);
        if !result.grounded && tick > 5 {
            airborne_ticks += 1;
        }
        if walker.pos.x > 0.0 {
            let ceiling = tunnel_floor(walker.pos.x) + TUNNEL_HEIGHT;
            assert!(
                walker.top() <= ceiling + 0.02,
                "tick {tick}: head {} above the ceiling {ceiling} at x {}",
                walker.top(),
                walker.pos.x
            );
        }
    }
    assert!(trace.worst_move <= MAX_TICK_MOVE, "{trace:?}");
    assert!(
        trace.worst_xz_speed <= speed * 1.1,
        "no pops at the seam or ramp: {trace:?}"
    );
    assert!(airborne_ticks < 10, "lost the floor for {airborne_ticks} ticks");
    assert!(walker.pos.x > 25.0, "never stalled: x {}", walker.pos.x);
    assert!(
        (walker.pos.y - (2.5 + REST_Y)).abs() < 0.1,
        "on the upper floor: y {}",
        walker.pos.y
    );
}

/// Partner A P5 (no ceiling contact): a character jumping inside the tunnel is stopped by the mesh
/// ceiling (reported as a ceiling hit) and a dynamic body thrown up at 15 m/s never passes it.
#[test]
fn partner_a_p5_tunnel_ceiling_stops_a_jump_and_a_thrown_body() {
    let mut app = physics_app();
    tunnel_scene(&mut app);
    settle(&mut app);
    let mut walker = Walker::new(Vec3::new(5.0, REST_Y, 0.0));
    walker.vy = 9.0;
    let mut hit_ceiling = false;
    for tick in 0..90 {
        let result = walker.tick(&mut app, Vec3::ZERO);
        hit_ceiling |= result.ceiling_hit;
        assert!(
            walker.top() <= TUNNEL_HEIGHT + 0.02,
            "tick {tick}: head {} above the ceiling",
            walker.top()
        );
    }
    assert!(hit_ceiling, "the jump reported the ceiling");

    let rock = dynamic(
        &mut app,
        Vec3::new(5.0, 0.5, 0.0),
        RigidBody {
            ccd: true,
            ..RigidBody::dynamic()
        },
        sphere_collider(0.25, 2500.0),
    );
    app.update();
    set_velocity(&mut app, rock, Vec3::new(0.0, 15.0, 0.0), Vec3::ZERO);
    for tick in 0..120 {
        app.update();
        let y = position_of(&app, rock).y;
        assert!(
            y + 0.25 <= TUNNEL_HEIGHT + 0.05,
            "tick {tick}: thrown body at y {y} passed the ceiling"
        );
    }
}

// ---------------------------------------------------------------------------
// Partner A P6: chunks
// ---------------------------------------------------------------------------

/// Partner A P6 (chunks go through walls): 24 box chunks thrown at 30 m/s at a 0.5 m wall from
/// several angles and spins never end up inside it or past it.
#[test]
fn partner_a_p6_chunks_thrown_at_a_wall_never_end_inside_it() {
    let mut app = physics_app();
    ground_plate(&mut app, 0.0);
    // Wall slab x ∈ [-0.25, 0.25], 3 m tall, 12 m long.
    // 60 m long, so a chunk that bounces off sideways cannot pass round an end.
    static_box(&mut app, Vec3::new(0.0, 1.5, 0.0), Vec3::new(0.25, 1.5, 30.0));
    let half = 0.15;
    let mut chunks = Vec::new();
    for k in 0..24 {
        let chunk = dynamic(
            &mut app,
            Vec3::new(-4.0, 0.6 + (k % 4) as f32 * 0.5, -3.0 + (k / 4) as f32 * 1.2),
            RigidBody::dynamic(),
            box_collider(Vec3::splat(half), 2500.0),
        );
        chunks.push(chunk);
    }
    app.update();
    for (k, &chunk) in chunks.iter().enumerate() {
        let vz = ((k % 5) as f32 - 2.0) * 4.0;
        let vy = (k % 3) as f32 * 2.0;
        let linear = Vec3::new(30.0, vy, vz).normalize() * 30.0;
        let angular = Vec3::new((k % 7) as f32 - 3.0, (k % 4) as f32, (k % 3) as f32 - 1.0) * 6.0;
        set_velocity(&mut app, chunk, linear, angular);
    }
    for tick in 0..180 {
        app.update();
        for (k, &chunk) in chunks.iter().enumerate() {
            let p = position_of(&app, chunk);
            // A chunk centre is at least its smallest half extent from the wall face, less a
            // small solver penetration allowance; a tunnelled chunk shows x > 0.
            assert!(
                p.x <= -0.25 - half + 0.05,
                "tick {tick}: chunk {k} at {p} is inside or past the wall"
            );
        }
    }
}

/// Partner A P6 (chunks stack inside each other): 30 sphere chunks dropped into a 1.2 m bin never
/// interpenetrate by more than a solver allowance, and the settled pile has no overlaps.
#[test]
fn partner_a_p6_chunks_do_not_interpenetrate() {
    let mut app = physics_app();
    ground_plate(&mut app, 0.0);
    for (centre, half) in [
        (Vec3::new(0.7, 1.5, 0.0), Vec3::new(0.1, 1.5, 0.8)),
        (Vec3::new(-0.7, 1.5, 0.0), Vec3::new(0.1, 1.5, 0.8)),
        (Vec3::new(0.0, 1.5, 0.7), Vec3::new(0.8, 1.5, 0.1)),
        (Vec3::new(0.0, 1.5, -0.7), Vec3::new(0.8, 1.5, 0.1)),
    ] {
        static_box(&mut app, centre, half);
    }
    let radius = 0.2;
    let mut chunks = Vec::new();
    for k in 0..30 {
        let (i, j, l) = ((k % 3) as f32, ((k / 3) % 3) as f32, (k / 9) as f32);
        let jitter = (k % 2) as f32 * 0.02;
        chunks.push(dynamic(
            &mut app,
            Vec3::new(-0.4 + i * 0.4 + jitter, 0.5 + l * 0.45, -0.4 + j * 0.4),
            RigidBody::dynamic(),
            sphere_collider(radius, 2500.0),
        ));
    }
    let mut worst = f32::INFINITY;
    for _ in 0..300 {
        app.update();
        for a in 0..chunks.len() {
            for b in a + 1..chunks.len() {
                let d = position_of(&app, chunks[a]).distance(position_of(&app, chunks[b]));
                worst = worst.min(d);
            }
        }
    }
    assert!(
        worst >= 2.0 * radius - 0.08,
        "closest chunk centres during the drop {worst} m (touching = {} m)",
        2.0 * radius
    );
    for a in 0..chunks.len() {
        for b in a + 1..chunks.len() {
            let d = position_of(&app, chunks[a]).distance(position_of(&app, chunks[b]));
            assert!(
                d >= 2.0 * radius - 0.03,
                "settled chunks {a} and {b} overlap: {d} m"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Partner A P7: pickups on the real floor
// ---------------------------------------------------------------------------

/// Partner A P7 (pickups float): a pickup placed by the floor query over a rock, on a ledge and
/// under that ledge sits on the real floor there: dropped as a dynamic body, it neither falls
/// nor rises by more than 2 cm.
#[test]
fn partner_a_p7_pickups_placed_by_the_floor_query_sit_on_the_real_floor() {
    let mut app = physics_app();
    floor_scene(&mut app);
    settle(&mut app);
    let half = 0.2;
    let spots = [
        (16.0, 10.0, 0.5, ROCK_TOP),
        (-16.0, 10.0, 1.0, LEDGE_Y),
        (-16.0, 1.5, 1.0, 0.0),
    ];
    let mut pickups = Vec::new();
    for (x, probe_y, z, floor) in spots {
        let placed = floor_by_ray(&app, x, probe_y, z);
        assert!(
            placed.is_some_and(|y| (y - floor).abs() < 0.02),
            "placement at ({x}, {probe_y}, {z}) found {placed:?}, floor {floor}"
        );
        let y = placed.unwrap_or(floor) + half;
        pickups.push((
            dynamic(
                &mut app,
                Vec3::new(x, y, z),
                RigidBody::dynamic(),
                box_collider(Vec3::splat(half), 500.0),
            ),
            y,
        ));
    }
    steps(&mut app, 120);
    for (pickup, placed_y) in pickups {
        let y = position_of(&app, pickup).y;
        assert!(
            (y - placed_y).abs() < 0.02,
            "pickup placed at y {placed_y} moved to {y}"
        );
    }
}

// ---------------------------------------------------------------------------
// Partner A P8: sim-grid heightfield sampling
// ---------------------------------------------------------------------------

/// Sim-grid height of sample `(col, row)` (an arbitrary but non-planar pattern).
fn sim_grid_height(col: usize, row: usize) -> f32 {
    ((col * 7 + row * 13) % 11) as f32 * 0.25
}

/// Partner A P8 (sim ground and drawn ground disagree): a game's sim grid spaces `n` samples
/// `width / n` apart from its origin (sample `(c, r)` at `(c·width/n, r·width/n)`). Loaded into
/// a heightfield collider in sim-grid placement ([`Collider::sim_grid_heightfield`]), the
/// collision surface must pass through every sample. The engine terrain's placement (`scale` =
/// world width, samples `width / (n - 1)` apart, centred on the map) puts the samples up to one
/// spacing off and the heights a large fraction of a metre off.
#[test]
fn partner_a_p8_sim_grid_heightfield_matches_its_reference_samples() {
    let mut app = physics_app();
    let (width, n) = (64.0_f32, 64_usize);
    let mut heights = vec![0.0; n * n];
    for col in 0..n {
        for row in 0..n {
            heights[row + col * n] = sim_grid_height(col, row);
        }
    }
    // The sim grid's placement: sample (0, 0) at the world origin, `width / n` apart.
    let collider = Collider::sim_grid_heightfield(n, n, heights, width / n as f32).expect("a valid sim grid");
    app.world_mut().spawn((
        Transform::IDENTITY,
        RigidBody::static_body(),
        Collider {
            friction: 0.8,
            ..collider
        },
    ));
    settle(&mut app);
    let spacing = width / n as f32;
    let mut worst = (0.0_f32, 0, 0);
    for col in (0..n).step_by(5) {
        for row in (0..n).step_by(3) {
            let (x, z) = (col as f32 * spacing, row as f32 * spacing);
            let surface = floor_by_ray(&app, x, 50.0, z).unwrap_or(f32::NAN);
            let error = (surface - sim_grid_height(col, row)).abs();
            // A missing surface (NaN) counts as the worst sample.
            if error.is_nan() || error > worst.0 {
                worst = (error, col, row);
            }
        }
    }
    assert!(
        worst.0 < 0.01,
        "collision surface misses sim sample ({}, {}) by {} m",
        worst.1,
        worst.2,
        worst.0
    );
}

/// Sim-grid placement on a non-square grid on a moved body: 3 samples along X by 5 along Z,
/// 2 m apart, heights on the tilted plane `0.5 x + 0.25 z` (sample `(ix, iz)` at
/// `heights[iz + ix * 5]`). A plane reads the same under either cell diagonal, so every probe
/// has one exact answer; swapping the axes or the height order would tilt or stretch it.
#[test]
fn partner_a_p8_non_square_sim_grid_keeps_its_axes() {
    let mut app = physics_app();
    let (samples_x, samples_z, spacing) = (3_usize, 5_usize, 2.0_f32);
    let plane = |x: f32, z: f32| 0.5 * x + 0.25 * z;
    let mut heights = vec![0.0; samples_x * samples_z];
    for ix in 0..samples_x {
        for iz in 0..samples_z {
            heights[iz + ix * samples_z] = plane(ix as f32 * spacing, iz as f32 * spacing);
        }
    }
    let collider =
        Collider::sim_grid_heightfield(samples_x, samples_z, heights, spacing).expect("a valid sim grid");
    let origin = Vec3::new(10.0, 1.0, -4.0);
    app.world_mut().spawn((
        Transform::from_translation(origin),
        RigidBody::static_body(),
        collider,
    ));
    settle(&mut app);
    let map = app.world().resource::<PhysicsWorld>().floor_map();
    for (x, z) in [
        (0.5, 0.5),
        (3.5, 0.75),
        (1.25, 7.5),
        (3.75, 7.75),
        (2.0, 4.0),
        (0.3, 6.1),
    ] {
        let floor = map.floor_under(origin.x + x, 50.0, origin.z + z);
        let expected = origin.y + plane(x, z);
        assert!(
            floor.is_some_and(|y| (y - expected).abs() < 1.0e-3),
            "local ({x}, {z}): floor {floor:?}, expected {expected}"
        );
    }
    // Past the grid's +X edge (4 m) but inside its Z span (8 m): no floor.
    assert_eq!(map.floor_under(origin.x + 5.0, 50.0, origin.z + 6.0), None);
}

// ---------------------------------------------------------------------------
// Partner A P9: contact never adds energy
// ---------------------------------------------------------------------------

/// Partner A P9 (contact pumps energy), overlap start: a walker (capsule) and a hull (box) that
/// start 0.3 m interpenetrated and at rest, with gravity off, are separated without being
/// given speed: total kinetic energy stays near zero.
#[test]
fn partner_a_p9_overlapping_walker_and_hull_are_separated_without_gaining_energy() {
    let mut app = physics_app_with(zero_gravity());
    let walker = dynamic(
        &mut app,
        Vec3::new(-1.6 + 0.3, 0.0, 0.0),
        RigidBody::dynamic(),
        upright_capsule(0.9, 0.5, 900.0),
    );
    let hull = dynamic(
        &mut app,
        Vec3::new(0.0, 0.0, 0.0),
        RigidBody::dynamic(),
        box_collider(Vec3::new(1.1, 1.0, 1.5), 400.0),
    );
    settle(&mut app);
    let masses = (900.0 * capsule_volume(0.9, 0.5), 400.0 * 8.0 * 1.1 * 1.0 * 1.5);
    let mut peak = 0.0_f32;
    for _ in 0..120 {
        app.update();
        let ke = linear_ke(masses.0, velocity_of(&app, walker).linear)
            + linear_ke(masses.1, velocity_of(&app, hull).linear);
        peak = peak.max(ke);
    }
    // 0.1 m/s on both bodies is the bound.
    let bound = linear_ke(masses.0 + masses.1, Vec3::new(0.1, 0.0, 0.0));
    assert!(peak <= bound, "contact gave the pair {peak} J (bound {bound} J)");
}

/// Volume of a capsule (m³).
fn capsule_volume(half_height: f32, radius: f32) -> f32 {
    std::f32::consts::PI * radius * radius * (2.0 * half_height + 4.0 / 3.0 * radius)
}

/// Partner A P9 (contact pumps energy), driven contact: a walker whose gait sets its velocity to
/// 3 m/s into a resting hull every tick pushes it along; neither body ever exceeds 1.5× the
/// gait speed, and with gravity off the pair's energy never rises above what the gait put in.
#[test]
fn partner_a_p9_walker_pushing_a_hull_never_pumps_speed() {
    let mut app = physics_app_with(zero_gravity());
    let walker = dynamic(
        &mut app,
        Vec3::new(-3.0, 0.0, 0.0),
        RigidBody::dynamic(),
        upright_capsule(0.9, 0.5, 900.0),
    );
    let hull = dynamic(
        &mut app,
        Vec3::new(0.0, 0.0, 0.0),
        RigidBody::dynamic(),
        box_collider(Vec3::new(1.1, 1.0, 1.5), 400.0),
    );
    settle(&mut app);
    let gait = 3.0;
    let mut fastest = 0.0_f32;
    for _ in 0..300 {
        set_velocity(&mut app, walker, Vec3::new(gait, 0.0, 0.0), Vec3::ZERO);
        app.update();
        fastest = fastest
            .max(velocity_of(&app, walker).linear.length())
            .max(velocity_of(&app, hull).linear.length());
    }
    assert!(
        fastest <= gait * 1.5,
        "contact pumped a body to {fastest} m/s (gait {gait} m/s)"
    );
}

/// Partner A P9 (contact pumps energy), free collision: a walker at 5 m/s hits a resting hull with
/// restitution 1; at no tick is the pair's kinetic energy above the starting energy.
#[test]
#[cfg_attr(
    any(not(feature = "phys_v2"), feature = "rapier"),
    ignore = "fails on the current engine: a restitution-1 walker/hull hit leaves the pair with 7 % more linear kinetic energy than it started with; phys2 D10 adds energy-safe contact"
)]
fn partner_a_p9_elastic_walker_hull_collision_never_raises_energy() {
    let mut app = physics_app_with(zero_gravity());
    let mut capsule = upright_capsule(0.9, 0.5, 900.0);
    capsule.restitution = 1.0;
    capsule.friction = 0.0;
    let mut hull_collider = box_collider(Vec3::new(1.1, 1.0, 1.5), 400.0);
    hull_collider.restitution = 1.0;
    hull_collider.friction = 0.0;
    let walker = dynamic(&mut app, Vec3::new(-3.0, 0.0, 0.2), RigidBody::dynamic(), capsule);
    let hull = dynamic(&mut app, Vec3::ZERO, RigidBody::dynamic(), hull_collider);
    settle(&mut app);
    set_velocity(&mut app, walker, Vec3::new(5.0, 0.0, 0.0), Vec3::ZERO);
    let masses = (900.0 * capsule_volume(0.9, 0.5), 400.0 * 8.0 * 1.1 * 1.0 * 1.5);
    let start = linear_ke(masses.0, Vec3::new(5.0, 0.0, 0.0));
    for tick in 0..180 {
        app.update();
        let (vw, vh) = (velocity_of(&app, walker), velocity_of(&app, hull));
        let ke = linear_ke(masses.0, vw.linear) + linear_ke(masses.1, vh.linear);
        assert!(
            ke <= start * 1.001 + 1.0e-3,
            "tick {tick}: pair energy {ke} J above the starting {start} J"
        );
    }
}

/// Partner A P9 on the lockstep contact pass: a walker disc driven into a hull disc every tick
/// (overlapping at the start), resolved by `regia_detsim::contact`, never leaves the pass
/// with more kinetic energy than it entered with.
#[test]
fn partner_a_p9_lockstep_contact_pass_never_raises_energy() {
    let masses = [180.0_f32, 4000.0];
    let mut bodies = [
        BroadBody::new([-1.3, 0.0, 0.0], 0.6, [0.0, 1.8]),
        BroadBody::new([0.0, 0.0, 0.1], 1.0, [0.0, 2.0]),
    ];
    let props = [
        ContactBody {
            restitution: 0.3,
            max_push_m: 0.25,
            ..ContactBody::with_mass(masses[0])
        },
        ContactBody {
            restitution: 0.3,
            max_push_m: 0.25,
            ..ContactBody::with_mass(masses[1])
        },
    ];
    let mut vel = [[0.0_f32; 3]; 2];
    let cfg = ContactConfig::default();
    let mut rams: Vec<Ram> = Vec::new();
    let energy = |vel: &[[f32; 3]; 2]| -> f32 {
        masses
            .iter()
            .zip(vel.iter())
            .map(|(m, v)| 0.5 * m * (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]))
            .sum()
    };
    for tick in 0..600 {
        // Gait: the walker is driven at 3 m/s toward the hull.
        vel[0] = [3.0, 0.0, 0.0];
        let before = energy(&vel);
        rams.clear();
        let result = resolve_all_n2(&mut bodies, &props, &mut vel, &cfg, FloorRule::Bands, &mut rams);
        assert!(result.is_ok(), "tick {tick}: {result:?}");
        let after = energy(&vel);
        assert!(
            after <= before * 1.0001 + 1.0e-4,
            "tick {tick}: contact raised energy {before} J -> {after} J"
        );
        for (body, v) in bodies.iter_mut().zip(vel.iter()) {
            body.pos[0] += v[0] * DT;
            body.pos[2] += v[2] * DT;
        }
    }
}

// ---------------------------------------------------------------------------
// Partner A P10: slide along walls
// ---------------------------------------------------------------------------

/// Partner A P10 (hulls stuck against walls), kinematic mover: a character driven at 45° into a
/// long wall slides along it, keeping most of the along-wall part of its drive, every half
/// second, and never ends inside the wall.
#[test]
fn partner_a_p10_character_driven_into_a_wall_at_an_angle_slides_along_it() {
    let mut app = physics_app();
    ground_plate(&mut app, 0.0);
    // Wall face at z = 2.
    static_box(&mut app, Vec3::new(0.0, 1.5, 2.5), Vec3::new(40.0, 1.5, 0.5));
    settle(&mut app);
    let speed = 5.0;
    let drive = Vec3::new(1.0, 0.0, 1.0).normalize() * speed;
    let mut walker = Walker::new(Vec3::new(-20.0, REST_Y, 0.0));
    let mut window_start = walker.pos.x;
    for tick in 0..240 {
        walker.tick(&mut app, drive);
        assert!(
            walker.pos.z <= 2.0 - RADIUS + 0.02,
            "tick {tick}: inside the wall at z {}",
            walker.pos.z
        );
        if tick % 30 == 29 {
            let progress = walker.pos.x - window_start;
            let expected = drive.x * 0.5;
            assert!(
                progress >= expected * 0.7,
                "tick {tick}: moved {progress} m along the wall in 0.5 s (drive gives {expected} m)"
            );
            window_start = walker.pos.x;
        }
    }
}

/// Partner A P10 (hulls stuck against walls), dynamic hull: a hull whose drive sets its velocity
/// at 45° into a wall every tick slides along it and never stalls.
#[test]
fn partner_a_p10_dynamic_hull_driven_into_a_wall_slides_along_it() {
    let mut app = physics_app();
    ground_plate(&mut app, 0.0);
    static_box(&mut app, Vec3::new(0.0, 1.5, 2.5), Vec3::new(60.0, 1.5, 0.5));
    let hull = dynamic(
        &mut app,
        Vec3::new(-30.0, 0.61, 0.0),
        RigidBody::dynamic(),
        box_collider(Vec3::new(1.5, 0.6, 1.0), 300.0),
    );
    settle(&mut app);
    let speed = 8.0;
    let drive = Vec3::new(1.0, 0.0, 1.0).normalize() * speed;
    let mut window_start = position_of(&app, hull).x;
    for tick in 0..300 {
        let vy = velocity_of(&app, hull).linear.y;
        set_velocity(&mut app, hull, Vec3::new(drive.x, vy, drive.z), Vec3::ZERO);
        app.update();
        if tick % 30 == 29 {
            let x = position_of(&app, hull).x;
            assert!(
                // The drive presses the hull into the wall every tick, so Coulomb friction
                // (combined coefficient 0.7) removes up to 0.7 of the into-wall speed from the
                // along-wall speed each tick: the slide runs at roughly a quarter of the drive.
                // A stall, the reported failure, is no progress; a tenth of the along-wall
                // drive separates the two.
                x - window_start >= drive.x * 0.5 * 0.1,
                "tick {tick}: stalled against the wall, {} m in 0.5 s",
                x - window_start
            );
            window_start = x;
        }
    }
}

// ---------------------------------------------------------------------------
// Partner B #3: creases, slanted faces, crater rims
// ---------------------------------------------------------------------------

/// Partner B #3 (stuck in creases): a character driven along a V crease between two 35° faces,
/// with a 0.25 m sample notch in its path, keeps at least 80 % of its drive; driven across the
/// crease, it climbs out at the speed left after projection onto the face; it never moves more
/// than 1 m in a tick.
#[test]
fn partner_b_3_character_is_not_trapped_in_a_crease() {
    let mut app = physics_app();
    let slope = 35f32.to_radians().tan();
    let field = Heightfield::new(Vec3::ZERO, 80.0, 41, |x, z| {
        let notch = if (x - 6.0).abs() < 0.5 && z.abs() < 0.5 {
            -0.25
        } else {
            0.0
        };
        z.abs() * slope + notch
    });
    field.spawn(&mut app);
    settle(&mut app);
    let speed = 6.0;
    let mut walker = Walker::new(Vec3::new(-10.0, REST_Y + 0.5, 0.3));
    let mut trace = MoveTrace::default();
    for tick in 0..240 {
        let before = walker.pos;
        walker.tick(&mut app, Vec3::new(speed, 0.0, 0.0));
        trace.record(tick, before, walker.pos);
    }
    let along = walker.pos.x + 10.0;
    assert!(along >= 0.8 * speed * 4.0, "along the crease: {along} m in 4 s");
    let start_z = walker.pos.z;
    for tick in 240..420 {
        let before = walker.pos;
        walker.tick(&mut app, Vec3::new(0.0, 0.0, speed));
        trace.record(tick, before, walker.pos);
    }
    let across = walker.pos.z - start_z;
    // The mover projects the horizontal drive onto the 35° face, which keeps cos² 35° = 0.67 of
    // it on XZ. A trap, the reported failure, is no progress out of the crease; 60 % checks the
    // walker climbs out at the projected speed.
    assert!(
        across >= 0.6 * speed * 3.0,
        "out of the crease: {across} m in 3 s"
    );
    assert!(trace.worst_move <= MAX_TICK_MOVE, "{trace:?}");
}

/// Crater surface height at distance `r` from its centre: a bowl 2 m deep inside r = 8, an
/// inner rim face rising to 1.5 m at r = 9.5 and an outer face back to 0 at r = 12.
fn crater_height(r: f32) -> f32 {
    if r <= 8.0 {
        -2.0 + 2.0 * (r / 8.0) * (r / 8.0)
    } else if r <= 9.5 {
        (r - 8.0) / 1.5 * 1.5
    } else if r <= 12.0 {
        1.5 * (12.0 - r) / 2.5
    } else {
        0.0
    }
}

/// Partner B #3 (stuck on crater rims): a character starting in a crater bowl and driven straight
/// out over the rim gets out (past r = 13 in 5 s) without a tick over 1 m.
#[test]
fn partner_b_3_character_drives_out_over_a_crater_rim() {
    let mut app = physics_app();
    let field = Heightfield::new(Vec3::ZERO, 60.0, 121, |x, z| {
        crater_height((x * x + z * z).sqrt())
    });
    field.spawn(&mut app);
    settle(&mut app);
    let mut walker = Walker::new(Vec3::new(0.0, -2.0 + REST_Y + 0.2, 0.0));
    let mut trace = MoveTrace::default();
    for tick in 0..300 {
        let before = walker.pos;
        walker.tick(&mut app, Vec3::new(5.0, 0.0, 0.0));
        trace.record(tick, before, walker.pos);
    }
    assert!(walker.pos.x > 13.0, "out of the crater: x {}", walker.pos.x);
    assert!(trace.worst_move <= MAX_TICK_MOVE, "{trace:?}");
}

// ---------------------------------------------------------------------------
// Partner B #4: multi-floor support
// ---------------------------------------------------------------------------

/// Height of the lower floor under the hole in the multi-floor scene (m).
const LOWER_FLOOR_Y: f32 = -6.0;
/// Height of the deck over the hole (m).
const DECK_Y: f32 = 4.0;

/// Ground at y = 0 with the [-6, 6]² hole, a lower floor under the hole at
/// [`LOWER_FLOOR_Y`], and a deck over x ∈ [-12, 12], z ∈ [-2, 2] at [`DECK_Y`]. Returns
/// `(ground, lower floor, deck)`.
fn multi_floor_scene(app: &mut App) -> (Entity, Entity, Entity) {
    let terrain = Heightfield::new(Vec3::ZERO, 96.0, 49, |x, z| {
        if x.abs() < 5.0 && z.abs() < 5.0 {
            f32::NAN
        } else {
            0.0
        }
    });
    let ground = terrain.spawn(app);
    let lower = static_box(
        app,
        Vec3::new(0.0, LOWER_FLOOR_Y - 0.5, 0.0),
        Vec3::new(SHAFT_HALF, 0.5, SHAFT_HALF),
    );
    let deck = static_box(
        app,
        Vec3::new(0.0, DECK_Y - 0.25, 0.0),
        Vec3::new(12.0, 0.25, 2.0),
    );
    (ground, lower, deck)
}

/// Partner B #4 (missing support outside a hole, then a snap): a character walking along the
/// hole's edge, 0.6 m outside it, keeps ground support from the terrain on every tick and
/// never changes height.
#[test]
fn partner_b_4_walking_beside_a_hole_keeps_terrain_support() {
    let mut app = physics_app();
    let (ground, _, _) = multi_floor_scene(&mut app);
    settle(&mut app);
    let mut walker = Walker::new(Vec3::new(-12.0, REST_Y, SHAFT_HALF + RADIUS + 0.6));
    for tick in 0..300 {
        let result = walker.tick(&mut app, Vec3::new(4.0, 0.0, 0.0));
        if tick > 2 {
            assert!(
                result.grounded && result.ground_entity == ground,
                "tick {tick}: lost terrain support at x {}",
                walker.pos.x
            );
            assert!(
                (walker.pos.y - REST_Y).abs() < 0.05,
                "tick {tick}: height changed to {}",
                walker.pos.y
            );
        }
    }
}

/// Partner B #4 (support from the right layer): a character crossing the deck over the hole is
/// supported by the deck on every tick, never by the ground or the lower floor, and never
/// changes height.
#[test]
fn partner_b_4_deck_over_a_hole_supports_from_the_deck_layer() {
    let mut app = physics_app();
    let (_, _, deck) = multi_floor_scene(&mut app);
    settle(&mut app);
    let mut walker = Walker::new(Vec3::new(-11.0, DECK_Y + REST_Y, 0.0));
    for tick in 0..300 {
        let result = walker.tick(&mut app, Vec3::new(4.0, 0.0, 0.0));
        if tick > 2 && walker.pos.x < 11.0 {
            assert!(
                result.grounded && result.ground_entity == deck,
                "tick {tick}: not on the deck at x {}",
                walker.pos.x
            );
            assert!(
                (walker.pos.y - (DECK_Y + REST_Y)).abs() < 0.05,
                "tick {tick}: height changed to {}",
                walker.pos.y
            );
        }
    }
}

/// Partner B #4 (recovery snap): a character walking off the hole's edge falls to the lower floor
/// and lands on it; its height never rises on the way down (no recovery snap) and no tick
/// moves it further than its fall speed allows.
#[test]
fn partner_b_4_walking_into_the_hole_falls_to_the_lower_floor_without_a_snap() {
    let mut app = physics_app();
    let (_, lower, _) = multi_floor_scene(&mut app);
    settle(&mut app);
    let mut walker = Walker::new(Vec3::new(-10.0, REST_Y, 4.0));
    let mut last = None;
    for tick in 0..240 {
        let before = walker.pos;
        // The most this tick's fall can move it: its speed after a full tick of gravity.
        let fall_speed = walker.vy.abs() + G * DT;
        let drive = if walker.pos.x < -1.0 {
            Vec3::new(4.0, 0.0, 0.0)
        } else {
            Vec3::ZERO
        };
        let result = walker.tick(&mut app, drive);
        assert!(
            walker.pos.y <= before.y + 0.05,
            "tick {tick}: rose from {} to {}",
            before.y,
            walker.pos.y
        );
        let allowed = (fall_speed + 4.0) * DT + 0.1;
        assert!(
            (walker.pos - before).length() <= allowed,
            "tick {tick}: moved {} m (allowed {allowed} m)",
            (walker.pos - before).length()
        );
        last = Some(result);
    }
    let last = last.expect("ticks ran");
    assert!(
        last.grounded && last.ground_entity == lower,
        "landed on the lower floor"
    );
    assert!(
        (walker.pos.y - (LOWER_FLOOR_Y + REST_Y)).abs() < 0.1,
        "at the lower floor: y {}",
        walker.pos.y
    );
}

// ---------------------------------------------------------------------------
// Partner B #5: caves (static-mesh floor and ceiling)
// ---------------------------------------------------------------------------

/// Cave ceiling height at `x` (m): 2.6 m to x = 6, sloping down to 1.2 m at x = 8.
fn cave_ceiling(x: f32) -> f32 {
    2.6 - ((x - 6.0) / 2.0).clamp(0.0, 1.0) * 1.4
}

/// A closed mesh cave: floor at y = 0 over x ∈ [-2, 12], z ∈ [-3, 3], walls at z = ±3 and
/// x = -2 / 12, and a ceiling following [`cave_ceiling`].
fn cave_scene(app: &mut App) -> Entity {
    let mut mesh = Mesh::default();
    let (x0, x1, w) = (-2.0, 12.0, 3.0);
    mesh.floor(x0, x1, -w, w, 0.0);
    let xs = [x0, 6.0, 8.0, x1];
    for pair in xs.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let (ca, cb) = (cave_ceiling(a), cave_ceiling(b));
        mesh.quad(
            Vec3::new(a, ca, -w),
            Vec3::new(b, cb, -w),
            Vec3::new(b, cb, w),
            Vec3::new(a, ca, w),
        );
        mesh.quad(
            Vec3::new(a, 0.0, -w),
            Vec3::new(b, 0.0, -w),
            Vec3::new(b, cb, -w),
            Vec3::new(a, ca, -w),
        );
        mesh.quad(
            Vec3::new(a, 0.0, w),
            Vec3::new(a, ca, w),
            Vec3::new(b, cb, w),
            Vec3::new(b, 0.0, w),
        );
    }
    mesh.quad(
        Vec3::new(x0, 0.0, -w),
        Vec3::new(x0, cave_ceiling(x0), -w),
        Vec3::new(x0, cave_ceiling(x0), w),
        Vec3::new(x0, 0.0, w),
    );
    mesh.quad(
        Vec3::new(x1, 0.0, -w),
        Vec3::new(x1, 0.0, w),
        Vec3::new(x1, cave_ceiling(x1), w),
        Vec3::new(x1, cave_ceiling(x1), -w),
    );
    mesh.spawn(app)
}

/// Partner B #5 (no real caves): a character walking into a cave passage whose ceiling drops
/// below its height is stopped by the ceiling: its head never passes through the mesh, its
/// feet never sink through the floor, and it stays supported by the cave floor.
#[test]
fn partner_b_5_cave_ceiling_stops_a_walker_that_does_not_fit() {
    let mut app = physics_app();
    let cave = cave_scene(&mut app);
    settle(&mut app);
    let mut walker = Walker::new(Vec3::new(0.0, REST_Y, 0.0));
    for tick in 0..300 {
        let result = walker.tick(&mut app, Vec3::new(3.0, 0.0, 0.0));
        let head = Vec3::new(walker.pos.x, walker.pos.y + HALF_HEIGHT, 0.0);
        let clearance = cave_ceiling_clearance(head.x, head.y);
        assert!(
            clearance >= RADIUS - 0.03,
            "tick {tick}: head sphere at x {} y {} is {clearance} m from the ceiling (radius {RADIUS} m)",
            head.x,
            head.y
        );
        assert!(
            walker.pos.y - HALF_HEIGHT - RADIUS >= -0.02,
            "tick {tick}: feet through the floor, y {}",
            walker.pos.y
        );
        if tick > 2 {
            assert!(
                result.grounded && result.ground_entity == cave,
                "tick {tick}: lost the cave floor"
            );
        }
    }
    // The head sphere meets the sloped ceiling at x ≈ 7.0; it cannot get further.
    assert!(
        walker.pos.x > 4.0 && walker.pos.x < 7.1,
        "walked into the cave and stopped at the low ceiling: x {}",
        walker.pos.x
    );
}

/// Distance from the point `(x, y)` (in the cave's XY section) to the ceiling profile, negative
/// when the point is above it. Measured against the profile sampled every centimeter within 2 m.
fn cave_ceiling_clearance(x: f32, y: f32) -> f32 {
    if y >= cave_ceiling(x) {
        return -(y - cave_ceiling(x));
    }
    (-200..=200)
        .map(|k| {
            let sx = x + k as f32 * 0.01;
            ((sx - x).powi(2) + (cave_ceiling(sx) - y).powi(2)).sqrt()
        })
        .fold(f32::INFINITY, f32::min)
}

/// Partner B #5 (no real caves): a dynamic body thrown up at 20 m/s inside the cave never passes
/// the mesh ceiling and comes to rest on the cave floor.
#[test]
fn partner_b_5_cave_ceiling_and_floor_hold_a_thrown_body() {
    let mut app = physics_app();
    cave_scene(&mut app);
    settle(&mut app);
    let rock = dynamic(
        &mut app,
        Vec3::new(2.0, 0.5, 0.0),
        RigidBody {
            ccd: true,
            ..RigidBody::dynamic()
        },
        sphere_collider(0.25, 2500.0),
    );
    app.update();
    set_velocity(&mut app, rock, Vec3::new(1.0, 20.0, 0.5), Vec3::ZERO);
    for tick in 0..300 {
        app.update();
        let p = position_of(&app, rock);
        assert!(
            p.y + 0.25 <= cave_ceiling(p.x) + 0.05 && p.y - 0.25 >= -0.05,
            "tick {tick}: body at {p} left the cave"
        );
    }
}

// ---------------------------------------------------------------------------
// Partner B #8: contact reports with closing speed, in a fixed order
// ---------------------------------------------------------------------------

/// The closing speed a facade contact event carries.
fn reported_closing_speed(event: &CollisionStarted) -> Option<f32> {
    Some(event.closing_speed)
}

/// Two 0.5 m spheres on the x axis closing at `closing` m/s, with collision events on.
fn closing_pair(app: &mut App, centre: Vec3, closing: f32) -> (Entity, Entity) {
    let mut make = |x: f32, vx: f32| {
        let mut collider = sphere_collider(0.5, 1000.0);
        collider.active_events = ActiveEvents {
            collision: true,
            contact_force: false,
        };
        let e = dynamic(
            app,
            centre + Vec3::new(x, 0.0, 0.0),
            RigidBody::dynamic(),
            collider,
        );
        set_velocity(app, e, Vec3::new(vx, 0.0, 0.0), Vec3::ZERO);
        e
    };
    let a = make(-1.5, closing * 0.5);
    let b = make(1.5, -closing * 0.5);
    (a, b)
}

/// Partner B #8 (ram damage needs the closing speed): two bodies closing at 7 m/s raise a contact
/// event that carries their closing speed.
#[test]
fn partner_b_8_contact_event_carries_the_closing_speed() {
    let mut app = physics_app_with(zero_gravity());
    let (a, b) = closing_pair(&mut app, Vec3::ZERO, 7.0);
    let mut started = MessageCursor::<CollisionStarted>::default();
    let mut events = Vec::new();
    for _ in 0..60 {
        app.update();
        events.extend(read_new(&app, &mut started));
    }
    let event = events
        .iter()
        .find(|e| (e.entity_a == a && e.entity_b == b) || (e.entity_a == b && e.entity_b == a));
    assert!(event.is_some(), "the pair raised a contact event");
    let speed = event.and_then(reported_closing_speed);
    assert!(
        speed.is_some_and(|s| (s - 7.0).abs() < 0.35),
        "closing speed reported: {speed:?} (expected 7 m/s)"
    );
}

/// The closing speed of the first contact between a spinning two-sphere compound and a static
/// box. The compound's spheres (radius 0.5) sit at x = ±2 around the body origin, and the body
/// spins at -3 rad/s about Z, so the +x sphere sweeps down at 6 m/s onto the box top 0.1 m
/// below it. `compound_first` picks which collider is spawned first, which changes the pair's
/// collider order.
fn spinning_compound_closing_speed(compound_first: bool) -> Option<f32> {
    let mut app = physics_app_with(zero_gravity());
    let sphere = || ColliderShape::Sphere { radius: 0.5 };
    let mut collider = Collider {
        shape: ColliderShape::Compound {
            shapes: vec![
                (Transform::from_translation(Vec3::new(2.0, 0.0, 0.0)), sphere()),
                (Transform::from_translation(Vec3::new(-2.0, 0.0, 0.0)), sphere()),
            ],
        },
        density: 1000.0,
        ..Collider::default()
    };
    collider.active_events = ActiveEvents {
        collision: true,
        contact_force: false,
    };
    let spawn_box = |app: &mut App| {
        static_box(app, Vec3::new(2.0, -1.1, 0.0), Vec3::new(1.0, 0.5, 1.0));
    };
    if !compound_first {
        spawn_box(&mut app);
    }
    let body = dynamic(&mut app, Vec3::ZERO, RigidBody::dynamic(), collider);
    set_velocity(&mut app, body, Vec3::ZERO, Vec3::new(0.0, 0.0, -3.0));
    if compound_first {
        spawn_box(&mut app);
    }
    let mut started = MessageCursor::<CollisionStarted>::default();
    for _ in 0..30 {
        app.update();
        let events = read_new(&app, &mut started);
        if let Some(event) = events.iter().find(|e| e.entity_a == body || e.entity_b == body) {
            return Some(event.closing_speed);
        }
    }
    None
}

/// Partner B #8 on a compound collider: the closing speed is the relative velocity at the
/// contact point, including the spin term, whichever collider of the pair comes first. The
/// contact lands within 0.1 rad of the sphere's lowest point, so the expected speed is
/// 6 cos θ ≥ 5.97 m/s.
#[test]
fn partner_b_8_spinning_compound_reports_the_contact_point_speed() {
    for compound_first in [true, false] {
        let speed = spinning_compound_closing_speed(compound_first);
        assert!(
            speed.is_some_and(|s| (s - 6.0).abs() < 0.35),
            "compound spawned first: {compound_first}; closing speed reported: {speed:?} (expected 6 m/s)"
        );
    }
}

/// Runs three pairs that touch on the same tick, spawned in `order`, and returns the contact
/// events of that tick as entity indices `(lower, higher, event's own first entity)`. Indices,
/// not `Entity`'s `Ord`: that ordering does not follow the index, and the games key their
/// reports on the index.
fn same_tick_events(order: [usize; 3]) -> Vec<(u32, u32, u32)> {
    let mut app = physics_app_with(zero_gravity());
    let centres = [
        Vec3::new(0.0, 0.0, 0.0),
        Vec3::new(0.0, 0.0, 5.0),
        Vec3::new(0.0, 0.0, 10.0),
    ];
    for index in order {
        closing_pair(&mut app, centres[index], 6.0);
    }
    let mut started = MessageCursor::<CollisionStarted>::default();
    for _ in 0..60 {
        app.update();
        let events = read_new(&app, &mut started);
        if !events.is_empty() {
            return events
                .iter()
                .map(|e| {
                    let (a, b) = (e.entity_a.index_u32(), e.entity_b.index_u32());
                    (a.min(b), a.max(b), a)
                })
                .collect();
        }
    }
    Vec::new()
}

/// Partner B #8 (contact reports in a fixed order): when several pairs touch on the same tick,
/// their events come in ascending entity-index order with the lower index first, whatever order
/// the pairs were spawned in.
#[test]
#[cfg_attr(
    any(not(feature = "phys_v2"), feature = "rapier"),
    ignore = "fails on the current engine: same-tick contact events come in spatial order, not entity order (spawn order [2, 0, 1] reports indices 54, 56, 52); phys2 D6 orders contact events by entity"
)]
fn partner_b_8_same_tick_contact_events_come_in_entity_order() {
    for order in [[0, 1, 2], [2, 0, 1], [1, 2, 0]] {
        let events = same_tick_events(order);
        assert_eq!(
            events.len(),
            3,
            "spawn order {order:?}: three pairs touched together"
        );
        let mut sorted = events.clone();
        sorted.sort();
        assert_eq!(events, sorted, "spawn order {order:?}: events in entity order");
        for (lo, _, first) in &events {
            assert_eq!(lo, first, "spawn order {order:?}: lower entity first");
        }
    }
}

/// Partner B #8 on the lockstep contact pass: three disc pairs closing at different speeds on the
/// same tick produce ram reports carrying each pair's closing speed, in ascending pair order.
#[test]
fn partner_b_8_lockstep_rams_carry_closing_speed_in_pair_order() {
    let speeds = [4.0_f32, 9.0, 6.5];
    let mut bodies = Vec::new();
    let mut vel = Vec::new();
    for (k, s) in speeds.iter().enumerate() {
        let z = k as f32 * 10.0;
        // Radius 0.5 each, centres 0.9 apart: the pair overlaps by 0.1 m on this pass.
        bodies.push(BroadBody::new([-0.45, 0.0, z], 0.5, [0.0, 1.0]));
        bodies.push(BroadBody::new([0.45, 0.0, z], 0.5, [0.0, 1.0]));
        vel.push([s * 0.5, 0.0, 0.0]);
        vel.push([-s * 0.5, 0.0, 0.0]);
    }
    let props = vec![ContactBody::with_mass(1500.0); bodies.len()];
    let cfg = ContactConfig {
        ram_threshold_m_s: 0.0,
        ..ContactConfig::default()
    };
    let mut rams = Vec::new();
    let result = resolve_all_n2(&mut bodies, &props, &mut vel, &cfg, FloorRule::Bands, &mut rams);
    assert!(result.is_ok(), "{result:?}");
    let got: Vec<(usize, usize, f32)> = rams.iter().map(|r| (r.a, r.b, r.closing_speed_m_s)).collect();
    assert_eq!(got.len(), 3, "one ram per pair: {got:?}");
    for (k, (a, b, speed)) in got.iter().enumerate() {
        assert_eq!((*a, *b), (2 * k, 2 * k + 1), "pair order: {got:?}");
        assert!(
            (speed - speeds[k]).abs() < 1.0e-3,
            "pair {k} closing speed {speed}"
        );
    }
}

// ---------------------------------------------------------------------------
// Partner B #12: debris settles without jitter
// ---------------------------------------------------------------------------

/// Partner B #12 (chunks and debris look bad): 40 spinning box chunks dropped in a heap settle
/// within 5 s and then hold still: over the next 2 s no chunk moves more than 1 mm in a tick,
/// none sinks into the ground, and none is still moving faster than 2 cm/s.
#[test]
fn partner_b_12_debris_heap_settles_without_jitter() {
    let mut app = physics_app();
    ground_plate(&mut app, 0.0);
    let half = Vec3::new(0.2, 0.1, 0.15);
    let mut chunks = Vec::new();
    for k in 0..40 {
        let (i, j, l) = ((k % 4) as f32, ((k / 4) % 5) as f32, (k / 20) as f32);
        chunks.push(dynamic(
            &mut app,
            Vec3::new(-0.8 + i * 0.5, 1.0 + l * 0.8 + j * 0.3, -1.0 + j * 0.5),
            RigidBody::dynamic(),
            box_collider(half, 2000.0),
        ));
    }
    app.update();
    for (k, &chunk) in chunks.iter().enumerate() {
        let spin = Vec3::new((k % 5) as f32 - 2.0, (k % 3) as f32 - 1.0, (k % 7) as f32 - 3.0) * 4.0;
        let push = Vec3::new((k % 3) as f32 - 1.0, 0.0, (k % 4) as f32 - 1.5);
        set_velocity(&mut app, chunk, push, spin);
    }
    steps(&mut app, 300);
    let mut previous: Vec<Vec3> = chunks.iter().map(|&c| position_of(&app, c)).collect();
    let mut worst = 0.0_f32;
    for _ in 0..120 {
        app.update();
        for (k, &chunk) in chunks.iter().enumerate() {
            let p = position_of(&app, chunk);
            worst = worst.max(p.distance(previous[k]));
            previous[k] = p;
            assert!(p.y >= half.y - 0.03, "chunk {k} sank to y {}", p.y);
        }
    }
    assert!(
        worst <= 1.0e-3,
        "a settled chunk still moved {worst} m in one tick"
    );
    for (k, &chunk) in chunks.iter().enumerate() {
        let v = velocity_of(&app, chunk).linear.length();
        assert!(v <= 0.02, "chunk {k} still moving at {v} m/s");
    }
}

// ---------------------------------------------------------------------------
// Rigid-body quality bars
// ---------------------------------------------------------------------------

/// RB-1 (box stack): a 20-high stack of 1 m boxes rests for 10 simulated minutes. Sleeping is
/// off so the solver itself must hold the stack; the top box drifts less than 5 cm sideways,
/// sinks less than 5 cm and tilts less than 2°.
#[test]
#[cfg_attr(
    any(not(feature = "phys_v2"), feature = "rapier"),
    ignore = "fails on the current engine: the stack compresses and the top box sinks 10.6 cm in the first minute (drift and tilt hold); phys2 S1 replaces the solver core"
)]
fn rb1_twenty_box_stack_rests_for_ten_minutes() {
    let mut app = physics_app();
    ground_plate(&mut app, 0.0);
    let mut boxes = Vec::new();
    for i in 0..20 {
        boxes.push(dynamic(
            &mut app,
            Vec3::new(0.0, 0.5 + i as f32, 0.0),
            RigidBody {
                can_sleep: false,
                ..RigidBody::dynamic()
            },
            box_collider(Vec3::splat(0.5), 500.0),
        ));
    }
    let top = boxes[19];
    let start = Vec3::new(0.0, 19.5, 0.0);
    for minute in 0..10 {
        steps(&mut app, 3600);
        let p = position_of(&app, top);
        let tilt = rotation_of(&app, top).angle_between(Quat::IDENTITY).to_degrees();
        let drift = Vec3::new(p.x - start.x, 0.0, p.z - start.z).length();
        assert!(
            drift < 0.05 && start.y - p.y < 0.05 && tilt < 2.0,
            "minute {}: top box at {p}, drift {drift} m, tilt {tilt}°",
            minute + 1
        );
    }
}

/// Signed hinge angle about the parent's Z axis and the off-axis error, from the relative
/// rotation of child to parent (rad).
fn hinge_angles(parent: Quat, child: Quat) -> (f32, f32) {
    let rel = parent.inverse() * child;
    let twist = 2.0 * rel.z.atan2(rel.w);
    let twist = if twist > std::f32::consts::PI {
        twist - std::f32::consts::TAU
    } else if twist < -std::f32::consts::PI {
        twist + std::f32::consts::TAU
    } else {
        twist
    };
    let off_axis = (rel * Vec3::Z).angle_between(Vec3::Z);
    (twist, off_axis)
}

/// RB-2 (ragdoll limits): a hanging arm (torso box, upper arm and forearm boxes on hinges
/// about Z with limits ±60° at the shoulder and 0..120° at the elbow) is struck by a 10 kg
/// projectile at 50 m/s, once in the hinge plane and once across it. At every tick the hinge
/// angles stay within 5° of their limits, the off-axis error stays under 5° and the anchors
/// stay within 5 cm.
#[test]
#[cfg_attr(
    any(not(feature = "phys_v2"), feature = "rapier"),
    ignore = "fails on the current engine: the shoulder anchors open 8 cm on the impact tick; phys2 S5 replaces the joint solver"
)]
fn rb2_ragdoll_joints_hold_limits_under_a_50_m_s_impact() {
    for across in [false, true] {
        let mut app = physics_app_with(zero_gravity());
        let torso = dynamic(
            &mut app,
            Vec3::new(0.0, 2.0, 0.0),
            RigidBody::dynamic(),
            box_collider(Vec3::new(0.2, 0.3, 0.12), 1000.0),
        );
        let limb = Vec3::new(0.05, 0.15, 0.05);
        let upper = dynamic(
            &mut app,
            Vec3::new(0.0, 1.55, 0.0),
            RigidBody::dynamic(),
            box_collider(limb, 1000.0),
        );
        let fore = dynamic(
            &mut app,
            Vec3::new(0.0, 1.25, 0.0),
            RigidBody::dynamic(),
            box_collider(limb, 1000.0),
        );
        let shoulder = (-60f32.to_radians(), 60f32.to_radians());
        let elbow = (0.0, 120f32.to_radians());
        app.world_mut().entity_mut(torso).insert((
            Joint {
                kind: JointKind::Revolute {
                    axis: Vec3::Z,
                    limits: Some(shoulder),
                    motor: None,
                },
                connected: upper,
                anchor: Vec3::new(0.0, -0.3, 0.0),
                connected_anchor: Vec3::new(0.0, 0.15, 0.0),
                break_force: 0.0,
            },
            JointNoContacts,
        ));
        app.world_mut().entity_mut(upper).insert((
            Joint {
                kind: JointKind::Revolute {
                    axis: Vec3::Z,
                    limits: Some(elbow),
                    motor: None,
                },
                connected: fore,
                anchor: Vec3::new(0.0, -0.15, 0.0),
                connected_anchor: Vec3::new(0.0, 0.15, 0.0),
                break_force: 0.0,
            },
            JointNoContacts,
        ));
        // 10 kg: a 0.1 m sphere at 2387 kg/m³.
        let (from, vel) = if across {
            (Vec3::new(0.0, 1.2, -1.5), Vec3::new(0.0, 0.0, 50.0))
        } else {
            (Vec3::new(-1.5, 1.2, 0.0), Vec3::new(50.0, 0.0, 0.0))
        };
        let shot = dynamic(
            &mut app,
            from,
            RigidBody {
                ccd: true,
                ..RigidBody::dynamic()
            },
            sphere_collider(0.1, 2387.0),
        );
        settle(&mut app);
        set_velocity(&mut app, shot, vel, Vec3::ZERO);
        let tolerance = 5f32.to_radians();
        for tick in 0..120 {
            app.update();
            let (rt, ru, rf) = (
                rotation_of(&app, torso),
                rotation_of(&app, upper),
                rotation_of(&app, fore),
            );
            for (name, parent, child, (lo, hi)) in [("shoulder", rt, ru, shoulder), ("elbow", ru, rf, elbow)]
            {
                let (angle, off) = hinge_angles(parent, child);
                assert!(
                    angle >= lo - tolerance && angle <= hi + tolerance && off <= tolerance,
                    "across {across}, tick {tick}: {name} at {}° (limits {}°..{}°), off axis {}°",
                    angle.to_degrees(),
                    lo.to_degrees(),
                    hi.to_degrees(),
                    off.to_degrees()
                );
            }
            let gaps = [
                (
                    position_of(&app, torso) + rt * Vec3::new(0.0, -0.3, 0.0),
                    position_of(&app, upper) + ru * Vec3::new(0.0, 0.15, 0.0),
                ),
                (
                    position_of(&app, upper) + ru * Vec3::new(0.0, -0.15, 0.0),
                    position_of(&app, fore) + rf * Vec3::new(0.0, 0.15, 0.0),
                ),
            ];
            for (k, (a, b)) in gaps.iter().enumerate() {
                assert!(
                    a.distance(*b) <= 0.05,
                    "across {across}, tick {tick}: joint {k} opened to {} m",
                    a.distance(*b)
                );
            }
        }
    }
}

/// RB-3 (tunnelling): a 500 m/s, 2 cm bullet fired at a 0.1 m static wall never passes it.
#[test]
fn rb3_bullet_at_500_m_s_does_not_tunnel_a_thin_wall() {
    let mut app = physics_app_with(zero_gravity());
    // Wall slab x ∈ [-0.05, 0.05].
    static_box(&mut app, Vec3::ZERO, Vec3::new(0.05, 2.0, 2.0));
    let bullet = dynamic(
        &mut app,
        Vec3::new(-20.0, 0.0, 0.0),
        RigidBody {
            ccd: true,
            ..RigidBody::dynamic()
        },
        sphere_collider(0.02, 11000.0),
    );
    settle(&mut app);
    set_velocity(&mut app, bullet, Vec3::new(500.0, 0.0, 0.0), Vec3::ZERO);
    for tick in 0..60 {
        app.update();
        let x = position_of(&app, bullet).x;
        assert!(x < 0.0, "tick {tick}: bullet at x {x} passed the wall");
    }
}

/// RB-3 (tunnelling, speed kept): a 500 m/s bullet keeps its speed in flight, so it covers
/// the 20 m to the wall in its first three ticks rather than being slowed to a per-body
/// speed cap that a v2 solver must not have.
#[test]
#[cfg_attr(
    any(not(feature = "phys_v2"), feature = "rapier"),
    ignore = "fails on the current engine: rapier caps a body's speed at 400 m/s; phys2 S3 (speculative contacts + TOI) carries full-speed bodies"
)]
fn rb3_bullet_keeps_500_m_s_in_flight() {
    let mut app = physics_app_with(zero_gravity());
    let bullet = dynamic(
        &mut app,
        Vec3::new(-20.0, 0.0, 0.0),
        RigidBody {
            ccd: true,
            ..RigidBody::dynamic()
        },
        sphere_collider(0.02, 11000.0),
    );
    settle(&mut app);
    set_velocity(&mut app, bullet, Vec3::new(500.0, 0.0, 0.0), Vec3::ZERO);
    let before = position_of(&app, bullet).x;
    app.update();
    let travelled = position_of(&app, bullet).x - before;
    assert!(
        (travelled - 500.0 * DT).abs() < 0.05,
        "one tick at 500 m/s covers {} m; the body moved {travelled} m",
        500.0 * DT
    );
}
