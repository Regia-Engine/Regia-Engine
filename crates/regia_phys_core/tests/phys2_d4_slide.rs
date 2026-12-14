// SPDX-License-Identifier: MPL-2.0
//! The swept collide-and-slide mover (ADR-14551): the numeric bar, the scripted-walk golden, and the
//! snap, speed-spike and stuck-against-wall repros.
//!
//! - `corridor_bar_10000_random_moves`: a capsule never ends overlapping static geometry deeper than
//!   the skin, and no swept leg ends beyond the first hit along it (checked by an independent
//!   per-piece cast).
//! - `swept_walk_golden`: a 600-step scripted walk through corners, ramps and a ceiling pinch, same
//!   hash in `Mode::Strict` and `Mode::Fast`, locked.
//! - `repro_*`: the snap and speed-spike course (step, angled wall, inside corner, walk-off), a body
//!   spawned inside a wall, a hull driven into a wall at 45 degrees and buried, a body sliding along
//!   a wall it drives into at 45 degrees, and a tall ledge the body must not snap onto.

#[path = "support/rng.rs"]
mod rng;

use regia_phys_core::constants::LINEAR_SLOP;
use regia_phys_core::det_math::Mode;
use regia_phys_core::float::det_min;
use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::linalg::Vec3;
use regia_phys_core::math::sqrt;
use regia_phys_core::motion::mover_world::{ConvexPiece, ConvexSet, MoverBody, MoverRole};
use regia_phys_core::motion::{MoverShape, SweptSlide, SweptSlideParams};
use regia_phys_core::query::world::{QueryShape, ShapeCastInput, ShapeLookup};
use rng::Rng;

const TAG: u64 = u64::from_le_bytes(*b"RGD4SLID");
const DT: f32 = 1.0 / 60.0;
const GRAVITY: f32 = 9.81;

/// The mover rests exactly at skin depth (the solver and the guard both stop there), so a depth check
/// against the skin needs the f32 error of the independent GJK separation measurement: about 1e-7 m
/// at these coordinates, bounded here at 1e-5 m.
const DEPTH_TOL: f32 = 1e-5;

// Locked on x86-64 Linux and verified bit-identical on aarch64 under qemu-user.
const LOCKED_WALK: u64 = 0x7a56_5548_9bb7_ef84;

fn signed(rng: &mut Rng, span: f32) -> f32 {
    (rng.f32() * 2.0 - 1.0) * span
}

fn cuboid(set: &mut ConvexSet, id: u64, center: Vec3, half: Vec3) -> u32 {
    set.add(ConvexPiece::cuboid(center, half, MoverBody::fixed(id)))
        .expect("cuboid")
}

/// A wedge rising along +x from `x0` to `x1` (height `h`), `z` in `[z0, z1]`, base at `y = 0`.
fn ramp(set: &mut ConvexSet, id: u64, x0: f32, x1: f32, z0: f32, z1: f32, h: f32) -> u32 {
    let points = vec![
        Vec3::new(x0, 0.0, z0),
        Vec3::new(x1, 0.0, z0),
        Vec3::new(x1, h, z0),
        Vec3::new(x0, 0.0, z1),
        Vec3::new(x1, 0.0, z1),
        Vec3::new(x1, h, z1),
    ];
    set.add(ConvexPiece {
        points,
        radius: 0.0,
        body: MoverBody::fixed(id),
    })
    .expect("ramp")
}

/// An L-shaped corridor with a ramp, a raised deck, pillars and a ceiling pinch. Floor top at
/// `y = 0`. The first leg runs along +x (`z` in `[-2, 2]`, `x` in `[-20, 20]`), the second along +z
/// from the far end (`x` in `[16, 20]`, `z` up to `24`).
fn corridor() -> ConvexSet {
    let mut set = ConvexSet::new();
    let mut id = 1u64;
    let mut next = || {
        id += 1;
        id
    };
    cuboid(
        &mut set,
        next(),
        Vec3::new(0.0, -0.5, 10.0),
        Vec3::new(30.0, 0.5, 30.0),
    );
    // First leg walls.
    cuboid(
        &mut set,
        next(),
        Vec3::new(0.0, 2.0, -2.5),
        Vec3::new(20.5, 2.0, 0.5),
    );
    cuboid(
        &mut set,
        next(),
        Vec3::new(-2.0, 2.0, 2.5),
        Vec3::new(18.0, 2.0, 0.5),
    );
    cuboid(
        &mut set,
        next(),
        Vec3::new(-20.5, 2.0, 0.0),
        Vec3::new(0.5, 2.0, 3.0),
    );
    // Second leg walls and end cap; the corner at (16, 2) is an inside corner on one side and an
    // outside corner on the other.
    cuboid(
        &mut set,
        next(),
        Vec3::new(20.5, 2.0, 11.0),
        Vec3::new(0.5, 2.0, 14.0),
    );
    cuboid(
        &mut set,
        next(),
        Vec3::new(15.5, 2.0, 13.5),
        Vec3::new(0.5, 2.0, 11.0),
    );
    cuboid(
        &mut set,
        next(),
        Vec3::new(18.0, 2.0, 24.5),
        Vec3::new(3.0, 2.0, 0.5),
    );
    // A ramp up to a deck, and a pillar.
    ramp(&mut set, next(), -12.0, -8.0, -2.0, 0.0, 1.0);
    cuboid(
        &mut set,
        next(),
        Vec3::new(-6.0, 0.5, -1.0),
        Vec3::new(2.0, 0.5, 1.0),
    );
    cuboid(
        &mut set,
        next(),
        Vec3::new(4.0, 2.0, 0.8),
        Vec3::new(0.4, 2.0, 0.4),
    );
    // Ceiling pinch: a slab whose underside is at 1.6 m across the second leg.
    cuboid(
        &mut set,
        next(),
        Vec3::new(18.0, 2.3, 16.0),
        Vec3::new(2.0, 0.7, 1.0),
    );
    // A low step.
    cuboid(
        &mut set,
        next(),
        Vec3::new(18.0, 0.15, 8.0),
        Vec3::new(2.0, 0.15, 1.0),
    );
    set
}

fn capsule() -> MoverShape {
    MoverShape::upright_capsule(0.5, 0.4)
}

fn placed(shape: &MoverShape, pos: Vec3) -> Vec<Vec3> {
    shape.points.iter().map(|p| pos + *p).collect()
}

/// Deepest overlap of `shape` at `pos` with any piece (negative separation), `0` when clear.
fn deepest(set: &ConvexSet, shape: &MoverShape, pos: Vec3) -> f32 {
    let pts = placed(shape, pos);
    let q = QueryShape {
        points: &pts,
        radius: shape.radius,
    };
    let mut low = 0.0f32;
    for id in 0..set.pieces().len() as u32 {
        if set.pieces()[id as usize].body.role != MoverRole::Obstacle {
            continue;
        }
        let sep = set.separation(id, &q).expect("piece");
        low = det_min(low, sep);
    }
    low
}

/// Independent first-hit fraction of the straight leg `a -> b`: per-piece shape casts, skipping
/// pieces touched at fraction 0 (they are held by planes, not casts).
fn first_hit(set: &ConvexSet, shape: &MoverShape, a: Vec3, b: Vec3) -> f32 {
    let pts = placed(shape, a);
    let input = ShapeCastInput {
        shape: QueryShape {
            points: &pts,
            radius: shape.radius,
        },
        translation: b - a,
        max_fraction: 1.0,
        can_encroach: true,
    };
    let mut f = 1.0f32;
    for id in 0..set.pieces().len() as u32 {
        if let Some(hit) = set.shape_cast(id, &input)
            && hit.fraction > 0.0
        {
            f = det_min(f, hit.fraction);
        }
    }
    f
}

#[test]
fn corridor_bar_10000_random_moves() {
    let set = corridor();
    let world = set.mover_world();
    let params = SweptSlideParams::REGIA;
    let shape = capsule();
    let mut mover = SweptSlide::new(params, shape.clone(), &world);
    let mut rng = Rng::new(0xd451_1700_0b42);
    let mut pos = Vec3::new(-15.0, 0.9 + 0.01, 0.0);
    let mut v = Vec3::ZERO;
    let mut trace = Vec::new();
    let mut worst_depth = 0.0f32;
    let mut legs = 0u32;
    for i in 0..10_000u32 {
        // Mostly walking speeds, with occasional very fast moves that would tunnel a thin wall.
        let speed = if i % 97 == 0 {
            600.0
        } else {
            3.0 + rng.f32() * 12.0
        };
        let dir = Vec3::new(
            signed(&mut rng, 1.0),
            signed(&mut rng, 0.3),
            signed(&mut rng, 1.0),
        )
        .normalize();
        v = Vec3::new(dir.x * speed, v.y - GRAVITY * DT + dir.y * speed, dir.z * speed);
        let target = pos + DT * v;
        trace.clear();
        let r = mover.move_shape_traced(pos, v, target, &mut trace);
        let mut a = pos;
        for &b in &trace {
            if b != a {
                let f = first_hit(&set, &shape, a, b);
                let past = (1.0 - f) * (b - a).length();
                assert!(
                    past <= 0.5 * LINEAR_SLOP,
                    "move {i}: leg {a:?} -> {b:?} ends {past} m past the first hit (fraction {f})"
                );
                legs += 1;
            }
            let depth = deepest(&set, &shape, b);
            worst_depth = det_min(worst_depth, depth);
            assert!(
                depth >= -(params.skin + DEPTH_TOL),
                "move {i}: ends {depth} deep at {b:?} (skin {})",
                params.skin
            );
            a = b;
        }
        assert_eq!(a, r.position);
        pos = r.position;
        v = r.velocity;
        // Keep the walk inside the corridor area: respawn when it leaves the play space.
        if pos.y < -5.0 || pos.y > 10.0 || pos.x.abs() > 25.0 || pos.z < -5.0 || pos.z > 28.0 {
            pos = Vec3::new(-15.0, 0.91, 0.0);
            v = Vec3::ZERO;
        }
    }
    println!("corridor bar: worst depth {worst_depth}, legs {legs}");
    assert!(legs > 10_000);
}

fn run_walk(mode: Mode) -> u64 {
    let _fp = mode.enter_step();
    let set = corridor();
    let world = set.mover_world();
    let mut mover = SweptSlide::new(SweptSlideParams::REGIA, capsule(), &world);
    let mut mix = Mix::new_raw(TAG);
    let mut pos = Vec3::new(-18.0, 0.91, 0.5);
    let mut v = Vec3::ZERO;
    // Headings (x, z) at 5 m/s for 60 steps each: along the first leg over the ramp and deck, into
    // the pillar, into the inside corner, up the second leg over the step and under the pinch,
    // back, and diagonally into walls.
    let script: [(f32, f32); 10] = [
        (1.0, 0.0),
        (1.0, -0.3),
        (1.0, 0.4),
        (1.0, 0.0),
        (1.0, 0.0),
        (0.6, 1.0),
        (0.0, 1.0),
        (0.0, 1.0),
        (-1.0, -1.0),
        (1.0, 1.0),
    ];
    for step in 0..600usize {
        let (hx, hz) = script[step / 60];
        let h = Vec3::new(hx, 0.0, hz).normalize();
        v = Vec3::new(h.x * 5.0, v.y - GRAVITY * DT, h.z * 5.0);
        let r = mover.move_shape(pos, v, pos + DT * v);
        r.hash_into(&mut mix);
        pos = r.position;
        v = r.velocity;
    }
    pos.hash_into(&mut mix);
    mix.finish()
}

#[test]
fn swept_walk_golden() {
    let strict = run_walk(Mode::Strict);
    let fast = run_walk(Mode::Fast);
    println!("PLATFORM LEGS: swept_walk_golden 0x{strict:016x}");
    assert_eq!(strict, fast, "Strict and Fast differ");
    assert_eq!(
        strict, LOCKED_WALK,
        "swept_walk_golden moved: got 0x{strict:016x}"
    );
}

/// Drive a shape for `ticks` at horizontal `drive` with gravity; check every tick moves at most 1 m,
/// the velocity never exceeds 1.1x the drive speed horizontally, and, after the first `settle` ticks
/// (a buried start is pushed out then), neither does the horizontal displacement per tick. Returns
/// the final position.
fn drive(set: &ConvexSet, shape: MoverShape, start: Vec3, drive: Vec3, ticks: u32, settle: u32) -> Vec3 {
    let world = set.mover_world();
    let mut mover = SweptSlide::new(SweptSlideParams::REGIA, shape, &world);
    let mut pos = start;
    let mut v = Vec3::ZERO;
    let cap = sqrt(drive.x * drive.x + drive.z * drive.z) * 1.1;
    let mut trace = Vec::new();
    for t in 0..ticks {
        v = Vec3::new(drive.x, v.y - GRAVITY * DT, drive.z);
        trace.clear();
        let r = mover.move_shape_traced(pos, v, pos + DT * v, &mut trace);
        let d = r.position - pos;
        assert!(
            d.length() <= 1.0,
            "tick {t}: moved {} m ({d:?}) from {pos:?}, passes {trace:?}",
            d.length()
        );
        let xz = sqrt(d.x * d.x + d.z * d.z) / DT;
        assert!(
            t < settle || xz <= cap + 1e-3,
            "tick {t}: horizontal speed {xz} m/s over {cap} from {pos:?}, passes {trace:?}, {r:?}"
        );
        let speed = sqrt(r.velocity.x * r.velocity.x + r.velocity.z * r.velocity.z);
        assert!(speed <= cap + 1e-3, "tick {t}: velocity {speed} m/s over {cap}");
        pos = r.position;
        v = r.velocity;
    }
    pos
}

#[test]
fn repro_course_never_snaps() {
    let mut set = ConvexSet::new();
    cuboid(&mut set, 1, Vec3::new(0.0, -0.5, 0.0), Vec3::new(40.0, 0.5, 40.0));
    // A 0.3 m step across the path.
    cuboid(&mut set, 2, Vec3::new(6.0, 0.15, 0.0), Vec3::new(1.0, 0.15, 4.0));
    // A wall the drive meets at 30 degrees.
    cuboid(&mut set, 3, Vec3::new(14.0, 2.0, 0.0), Vec3::new(0.5, 2.0, 6.0));
    // An inside corner.
    cuboid(&mut set, 4, Vec3::new(-10.0, 2.0, 10.0), Vec3::new(4.0, 2.0, 0.5));
    cuboid(&mut set, 5, Vec3::new(-14.5, 2.0, 6.0), Vec3::new(0.5, 2.0, 4.0));
    // A 2.5 m deck to walk off.
    cuboid(
        &mut set,
        6,
        Vec3::new(0.0, 1.25, -15.0),
        Vec3::new(3.0, 1.25, 3.0),
    );

    let speed = 6.0;
    let c = capsule();
    drive(
        &set,
        c.clone(),
        Vec3::new(0.0, 0.91, 0.0),
        Vec3::new(speed, 0.0, 0.0),
        180,
        0,
    );
    let (s30, c30) = (0.5f32, 0.866_025_4f32);
    let end = drive(
        &set,
        c.clone(),
        Vec3::new(10.0, 0.91, 0.0),
        Vec3::new(c30 * speed, 0.0, s30 * speed),
        120,
        0,
    );
    assert!(end.x <= 13.5 - 0.4 + 0.02, "through the angled wall: {end:?}");
    let end = drive(
        &set,
        c.clone(),
        Vec3::new(-8.0, 0.91, 6.0),
        Vec3::new(-speed, 0.0, speed),
        120,
        0,
    );
    assert!(
        end.x >= -14.0 + 0.4 - 0.02 && end.z <= 9.5 - 0.4 + 0.02,
        "out of the inside corner: {end:?}"
    );
    let end = drive(
        &set,
        c,
        Vec3::new(0.0, 2.5 + 0.91, -15.0),
        Vec3::new(0.0, 0.0, speed),
        120,
        0,
    );
    assert!(end.y < 1.0, "never landed: {end:?}");
}

#[test]
fn repro_spawned_inside_wall_is_not_thrown() {
    let mut set = ConvexSet::new();
    cuboid(&mut set, 1, Vec3::new(0.0, -0.5, 0.0), Vec3::new(20.0, 0.5, 20.0));
    cuboid(&mut set, 2, Vec3::new(3.0, 2.0, 0.0), Vec3::new(0.5, 2.0, 5.0));
    // Capsule radius 0.4 at x = 2.8: 0.3 m inside the wall face at x = 2.5.
    let c = capsule();
    let start = Vec3::new(2.5 - 0.4 + 0.3, 0.91, 0.0);
    assert!(deepest(&set, &c, start) < -0.29);
    let world = set.mover_world();
    let mut mover = SweptSlide::new(SweptSlideParams::REGIA, c.clone(), &world);
    let mut pos = start;
    let mut v = Vec3::ZERO;
    for t in 0..30 {
        v.y -= GRAVITY * DT;
        let r = mover.move_shape(pos, v, pos + DT * v);
        assert!(
            (r.position - pos).length() <= 1.0,
            "tick {t}: thrown {:?}",
            r.position - pos
        );
        assert!(
            r.velocity.x.abs() < 1e-3 && r.velocity.z.abs() < 1e-3,
            "tick {t}: gained speed {:?}",
            r.velocity
        );
        pos = r.position;
        v = r.velocity;
    }
    assert!(
        deepest(&set, &c, pos) >= -(SweptSlideParams::REGIA.skin + DEPTH_TOL),
        "still buried at {pos:?}"
    );
    assert!(pos.x > 2.0 && pos.x < 2.2, "pushed to {pos:?}");
}

fn tank() -> MoverShape {
    let mut points = Vec::new();
    for i in 0..8u32 {
        let x = if i & 1 == 0 { -1.4 } else { 1.4 };
        let y = if i & 2 == 0 { -0.4 } else { 0.4 };
        let z = if i & 4 == 0 { -0.9 } else { 0.9 };
        points.push(Vec3::new(x, y, z));
    }
    MoverShape::hull(points, 0.1)
}

#[test]
fn repro_hull_into_wall_and_buried() {
    let mut set = ConvexSet::new();
    cuboid(&mut set, 1, Vec3::new(0.0, -0.5, 0.0), Vec3::new(40.0, 0.5, 40.0));
    cuboid(&mut set, 2, Vec3::new(0.0, 2.0, 10.0), Vec3::new(20.0, 2.0, 0.5));
    let speed = 10.0;
    let h = core::f32::consts::FRAC_1_SQRT_2;
    let end = drive(
        &set,
        tank(),
        Vec3::new(0.0, 0.51, 4.0),
        Vec3::new(h * speed, 0.0, h * speed),
        120,
        0,
    );
    assert!(end.z <= 9.5 - 1.0 + 0.03, "through the wall: {end:?}");
    assert!(end.x > 4.0, "stuck: {end:?}");
    // Buried 0.4 m: the hull's front face (z + 1.0) at 9.9 against the wall face at 9.5.
    let end = drive(
        &set,
        tank(),
        Vec3::new(0.0, 0.51, 9.5 - 1.0 + 0.4),
        Vec3::new(h * speed, 0.0, h * speed),
        60,
        1,
    );
    assert!(end.z <= 9.5 - 1.0 + 0.03, "still buried: {end:?}");
}

#[test]
fn repro_slides_along_wall_at_45_degrees() {
    let mut set = ConvexSet::new();
    cuboid(&mut set, 1, Vec3::new(0.0, -0.5, 0.0), Vec3::new(40.0, 0.5, 40.0));
    let wall = 5.0;
    cuboid(
        &mut set,
        2,
        Vec3::new(0.0, 2.0, wall + 0.5),
        Vec3::new(30.0, 2.0, 0.5),
    );
    let c = capsule();
    let world = set.mover_world();
    let mut mover = SweptSlide::new(SweptSlideParams::REGIA, c, &world);
    let drive = Vec3::new(4.0, 0.0, 4.0);
    let mut pos = Vec3::new(0.0, 0.91, wall - 0.4 - 0.05);
    let mut v = Vec3::ZERO;
    for half in 0..4 {
        let x0 = pos.x;
        for _ in 0..30 {
            v = Vec3::new(drive.x, v.y - GRAVITY * DT, drive.z);
            let r = mover.move_shape(pos, v, pos + DT * v);
            pos = r.position;
            v = r.velocity;
            assert!(pos.z <= wall - 0.4 + 0.02, "into the wall: {pos:?}");
        }
        let progress = pos.x - x0;
        assert!(
            progress >= 0.7 * drive.x * 0.5,
            "half-second {half}: slid only {progress} m"
        );
    }
}

#[test]
fn repro_tall_ledge_never_snaps_up() {
    let mut set = ConvexSet::new();
    // Floor at y = 2, a ledge whose top is 9 m higher.
    cuboid(&mut set, 1, Vec3::new(0.0, 1.5, 0.0), Vec3::new(40.0, 0.5, 40.0));
    cuboid(&mut set, 2, Vec3::new(10.0, 6.5, 0.0), Vec3::new(5.0, 4.5, 10.0));
    let c = capsule();
    let world = set.mover_world();
    let mut mover = SweptSlide::new(SweptSlideParams::REGIA, c, &world);
    let mut pos = Vec3::new(0.0, 2.91, 0.0);
    let mut v = Vec3::ZERO;
    let mut rng = Rng::new(18807);
    for t in 0..600 {
        let drive = Vec3::new(4.0 + rng.f32() * 20.0, 0.0, signed(&mut rng, 8.0));
        v = Vec3::new(drive.x, v.y - GRAVITY * DT, drive.z);
        let r = mover.move_shape(pos, v, pos + DT * v);
        let d = r.position - pos;
        assert!(d.y.abs() <= 0.5, "tick {t}: vertical snap {}", d.y);
        assert!(
            sqrt(d.x * d.x + d.z * d.z) <= 1.0,
            "tick {t}: horizontal snap {d:?}"
        );
        pos = r.position;
        v = r.velocity;
        assert!(
            pos.x <= 5.0 - 0.4 + 0.02 && pos.y < 3.5,
            "tick {t}: onto the ledge {pos:?}"
        );
    }
}

#[test]
fn obstacle_carries_push_body_passes() {
    let mut set = ConvexSet::new();
    cuboid(&mut set, 1, Vec3::new(0.0, -0.5, 0.0), Vec3::new(40.0, 0.5, 40.0));
    let obstacle = Vec3::new(-3.0, 0.0, 0.0);
    set.add(ConvexPiece::cuboid(
        Vec3::new(2.0, 1.0, 0.0),
        Vec3::new(0.5, 1.0, 2.0),
        MoverBody::body(10, MoverRole::Obstacle, obstacle),
    ))
    .expect("obstacle");
    set.add(ConvexPiece::cuboid(
        Vec3::new(-2.0, 1.0, 0.0),
        Vec3::new(0.5, 1.0, 2.0),
        MoverBody::body(11, MoverRole::Push, Vec3::ZERO),
    ))
    .expect("push");
    let world = set.mover_world();
    let mut mover = SweptSlide::new(SweptSlideParams::REGIA, MoverShape::sphere(0.4), &world);
    // Into an obstacle coming the other way: the mover takes the obstacle's speed along the normal.
    let start = Vec3::new(1.5 - 0.4 - 0.01, 0.4, 0.0);
    let v = Vec3::new(2.0, 0.0, 0.0);
    let r = mover.move_shape(start, v, start + 0.1 * v);
    assert!(
        r.position.x <= 1.5 - 0.4 + 0.02,
        "into the obstacle: {:?}",
        r.position
    );
    assert!((r.velocity.x + 3.0).abs() < 1e-4, "velocity {:?}", r.velocity);
    // Through the push body: nothing stops the mover.
    let start = Vec3::new(-0.5, 0.4, 0.0);
    let v = Vec3::new(-30.0, 0.0, 0.0);
    let r = mover.move_shape(start, v, start + 0.1 * v);
    assert!(
        (r.position - (start + 0.1 * v)).length() < 1e-5,
        "stopped at {:?}",
        r.position
    );
    assert!(!r.hit);
}

#[test]
fn sphere_capsule_hull_stay_out_of_a_box() {
    let mut set = ConvexSet::new();
    cuboid(&mut set, 1, Vec3::new(0.0, -0.5, 0.0), Vec3::new(40.0, 0.5, 40.0));
    cuboid(&mut set, 2, Vec3::new(0.0, 1.0, 0.0), Vec3::new(1.0, 1.0, 1.0));
    let world = set.mover_world();
    let shapes = [MoverShape::sphere(0.5), capsule(), tank()];
    let mut rng = Rng::new(7);
    for shape in shapes {
        let mut mover = SweptSlide::new(SweptSlideParams::REGIA, shape.clone(), &world);
        for i in 0..400 {
            let dir = Vec3::new(signed(&mut rng, 1.0), 0.0, signed(&mut rng, 1.0)).normalize();
            let (s, c) = (dir.z, dir.x);
            let lift = -shape.points.iter().fold(0.0f32, |m, p| det_min(m, p.y)) + shape.radius + 0.01;
            let start = Vec3::new(6.0 * c, lift, 6.0 * s);
            let v = Vec3::new(-c * 40.0, 0.0, -s * 40.0)
                + Vec3::new(signed(&mut rng, 5.0), 0.0, signed(&mut rng, 5.0));
            let r = mover.move_shape(start, v, start + 0.25 * v);
            let depth = deepest(&set, &shape, r.position);
            assert!(
                depth >= -(SweptSlideParams::REGIA.skin + DEPTH_TOL),
                "shape {i}: {depth} deep at {:?}",
                r.position
            );
        }
    }
}

#[test]
fn skin_and_iterations_are_parameters() {
    let set = corridor();
    let world = set.mover_world();
    for (skin, iterations) in [(0.01f32, 1u32), (0.02, 3), (0.015, 8)] {
        let params = SweptSlideParams {
            skin,
            move_iterations: iterations,
            ..SweptSlideParams::REGIA
        };
        let mut mover = SweptSlide::new(params, capsule(), &world);
        let mut pos = Vec3::new(-18.0, 0.91, 0.0);
        let mut v = Vec3::ZERO;
        for _ in 0..300 {
            v = Vec3::new(6.0, v.y - GRAVITY * DT, 3.0);
            let r = mover.move_shape(pos, v, pos + DT * v);
            assert!(r.passes <= iterations);
            pos = r.position;
            v = r.velocity;
            assert!(
                deepest(&set, &capsule(), pos) >= -(skin + DEPTH_TOL),
                "skin {skin}: {pos:?}"
            );
        }
    }
}
