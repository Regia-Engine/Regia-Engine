// SPDX-License-Identifier: MPL-2.0
//! Degenerate and bounding-property tests for `regia_phys_core::motion` (ADR-14467).
//!
//! - Swept contact: no contact for zero relative motion, a start already in contact, a move away
//!   from or parallel to a face, or non-finite inputs; every reported contact has a finite unit
//!   normal and a depth no larger than the relative travel, so backing out never leaves the path.
//! - Terrain wall slide: no change for zero or non-finite velocity; `y` is never changed, the
//!   horizontal move never exceeds the requested one, and the horizontal speed never grows.
//! - Mesh push and roof sweep: zero motion is a no-op; the roof sweep never moves a body further
//!   than its requested move; non-finite input does not panic.

#[path = "support/rng.rs"]
mod rng;

use regia_phys_core::collide::pool::{Geom, box_part};
use regia_phys_core::collide::sat::Supports;
use regia_phys_core::geom::height::{GridFrame, HeightGrid, HeightInterp};
use regia_phys_core::geom::tris::{LayeredGroundParams, StaticTriSet};
use regia_phys_core::linalg::{Vec3, sqrt};
use regia_phys_core::motion::mesh_push::{push_out, sweep_roofs};
use regia_phys_core::motion::sweep::{SweepParams, Swept, sphere_entry, swept_contact};
use regia_phys_core::motion::{SlideBody, SlideBranch, SlideMover, TerrainWallSlide};
use regia_phys_core::query::layered::LayeredGround;
use regia_phys_core::types::Basis3;
use rng::Rng;

const DT: f32 = 1.0 / 60.0;

fn uni(r: &mut Rng, lo: f32, hi: f32) -> f32 {
    lo + (hi - lo) * r.f32()
}

fn len(v: Vec3) -> f32 {
    sqrt(v.dot(v))
}

fn block(centre: [f32; 3], half: [f32; 3]) -> Geom {
    Geom::parts(vec![box_part(&Basis3::IDENTITY, centre, half)])
}

fn ball(radius: f32) -> Geom {
    Geom::Sphere {
        offset: Vec3::ZERO,
        radius,
    }
}

fn moving(geom: &Geom, start: Vec3, end: Vec3) -> Swept<'_> {
    Swept {
        start,
        position: end,
        geom,
        skip_in: None,
    }
}

fn contact(a: &Swept<'_>, b: &Swept<'_>) -> Option<(Vec3, f32)> {
    swept_contact(a, b, &mut Supports::new(64), &SweepParams::REGIA)
}

// ---- swept contact -------------------------------------------------------------------------

#[test]
fn sphere_entry_refuses_degenerate_starts_and_motions() {
    let r = 1.0;
    // Inside, on the surface, no motion, moving away, a tangent miss and a parallel miss.
    assert!(sphere_entry(Vec3::new(0.5, 0.0, 0.0), Vec3::new(-3.0, 0.0, 0.0), r).is_none());
    assert!(sphere_entry(Vec3::new(1.0, 0.0, 0.0), Vec3::new(-3.0, 0.0, 0.0), r).is_none());
    assert!(sphere_entry(Vec3::new(2.0, 0.0, 0.0), Vec3::ZERO, r).is_none());
    assert!(sphere_entry(Vec3::new(2.0, 0.0, 0.0), Vec3::new(3.0, 0.0, 0.0), r).is_none());
    assert!(sphere_entry(Vec3::new(2.0, 1.5, 0.0), Vec3::new(-4.0, 0.0, 0.0), r).is_none());
    assert!(sphere_entry(Vec3::new(2.0, 0.0, 0.0), Vec3::new(0.0, 0.0, 5.0), r).is_none());
    // Short of the sphere at the end of the move.
    assert!(sphere_entry(Vec3::new(3.0, 0.0, 0.0), Vec3::new(-1.5, 0.0, 0.0), r).is_none());
    // Non-finite inputs.
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert!(sphere_entry(Vec3::new(bad, 0.0, 0.0), Vec3::new(-3.0, 0.0, 0.0), r).is_none());
        assert!(sphere_entry(Vec3::new(2.0, 0.0, 0.0), Vec3::new(bad, 0.0, 0.0), r).is_none());
        assert!(sphere_entry(Vec3::new(2.0, 0.0, 0.0), Vec3::new(-3.0, 0.0, 0.0), bad).is_none());
    }
    // A straight hit enters at the surface with the normal along the motion.
    let (t, n) = sphere_entry(Vec3::new(3.0, 0.0, 0.0), Vec3::new(-4.0, 0.0, 0.0), r).expect("hit");
    assert!((t - 0.5).abs() < 1e-6, "{t}");
    assert!((n.x + 1.0).abs() < 1e-6 && n.y == 0.0 && n.z == 0.0, "{n:?}");
}

#[test]
fn swept_contact_ignores_zero_motion_start_in_contact_and_parallel_moves() {
    let prop = block([0.0, 0.0, 0.0], [2.0, 2.0, 0.05]);
    let still = moving(&prop, Vec3::ZERO, Vec3::ZERO);
    let bead = ball(0.1);
    let hull = block([0.0; 3], [0.3, 0.3, 0.3]);
    for geom in [&bead, &hull] {
        // Zero motion, in contact or not.
        for at in [Vec3::new(0.0, 0.0, -1.0), Vec3::new(0.0, 0.0, 0.0)] {
            assert!(contact(&moving(geom, at, at), &still).is_none());
            assert!(contact(&still, &moving(geom, at, at)).is_none());
        }
        // Both bodies moving together: no relative motion.
        let d = Vec3::new(0.0, 0.0, 3.0);
        let a = moving(geom, Vec3::new(0.0, 0.0, -1.0), Vec3::new(0.0, 0.0, -1.0) + d);
        let b = moving(&prop, Vec3::ZERO, d);
        assert!(contact(&a, &b).is_none());
        // Starting inside the prop and moving through it.
        let a = moving(geom, Vec3::ZERO, Vec3::new(0.0, 0.0, 1.0));
        assert!(
            contact(&a, &still).is_none(),
            "start in contact reported a contact"
        );
        // Moving away from the face.
        let a = moving(geom, Vec3::new(0.0, 0.0, -0.5), Vec3::new(0.0, 0.0, -2.0));
        assert!(contact(&a, &still).is_none());
        // Moving parallel to the face, clear of it.
        let a = moving(geom, Vec3::new(-5.0, 0.0, -0.6), Vec3::new(5.0, 0.0, -0.6));
        assert!(contact(&a, &still).is_none());
    }
}

#[test]
fn swept_contact_refuses_non_finite_input() {
    let prop = block([0.0, 0.0, 0.0], [2.0, 2.0, 0.05]);
    let bead = ball(0.1);
    let hull = block([0.0; 3], [0.3, 0.3, 0.3]);
    let still = moving(&prop, Vec3::ZERO, Vec3::ZERO);
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        for geom in [&bead, &hull] {
            let a = moving(geom, Vec3::new(0.0, 0.0, -1.0), Vec3::new(0.0, bad, 1.0));
            assert!(contact(&a, &still).is_none(), "{bad} end");
            assert!(contact(&still, &a).is_none(), "{bad} end, swapped");
            let a = moving(geom, Vec3::new(bad, 0.0, -1.0), Vec3::new(0.0, 0.0, 1.0));
            assert!(contact(&a, &still).is_none(), "{bad} start");
        }
        let a = moving(&bead, Vec3::new(0.0, 0.0, -1.0), Vec3::new(0.0, 0.0, 1.0));
        let b = moving(&bead, Vec3::new(0.0, 0.0, bad), Vec3::ZERO);
        assert!(contact(&a, &b).is_none(), "{bad} sphere pair");
    }
}

/// Every reported contact backs `a` out by no more than the relative travel along a finite unit
/// normal, over random sphere and box pairs in every pairing.
#[test]
fn swept_contact_never_backs_out_past_the_path() {
    let mut rng = Rng::new(0x6465_6765_6e31);
    let mut hits = [0u32; 4];
    for case in 0..20_000u32 {
        let shape = |rng: &mut Rng, sphere: bool| {
            if sphere {
                ball(uni(rng, 0.02, 1.0))
            } else {
                let half = [uni(rng, 0.02, 1.5), uni(rng, 0.02, 1.5), uni(rng, 0.02, 1.5)];
                let centre = [uni(rng, -0.3, 0.3), uni(rng, -0.3, 0.3), uni(rng, -0.3, 0.3)];
                block(centre, half)
            }
        };
        let kind = (case % 4) as usize;
        let ga = shape(&mut rng, kind & 1 == 0);
        let gb = shape(&mut rng, kind & 2 == 0);
        let mut v = || {
            Vec3::new(
                uni(&mut rng, -3.0, 3.0),
                uni(&mut rng, -3.0, 3.0),
                uni(&mut rng, -3.0, 3.0),
            )
        };
        let (sa, da, sb, db) = (v(), v().scale(1.5), v(), v().scale(0.5));
        let a = moving(&ga, sa, sa + da);
        let b = moving(&gb, sb, sb + db);
        let Some((n, depth)) = contact(&a, &b) else {
            continue;
        };
        hits[kind] += 1;
        let travel = da - db;
        assert!(
            n.x.is_finite() && n.y.is_finite() && n.z.is_finite(),
            "case {case}: {n:?}"
        );
        assert!((len(n) - 1.0).abs() < 1e-4, "case {case}: normal {n:?}");
        assert!(depth > 0.0 && depth.is_finite(), "case {case}: depth {depth}");
        assert!(
            depth <= len(travel) * (1.0 + 1e-5) + 1e-6,
            "case {case}: depth {depth} past travel {}",
            len(travel)
        );
    }
    assert!(
        hits.iter().all(|&h| h >= 100),
        "too few contacts per pairing: {hits:?}"
    );
}

// ---- terrain wall slide --------------------------------------------------------------------

const COLS: usize = 64;
const SPACING: f32 = 5.0;

/// Flat ground at 0 with a 40 m wall over the 5 m before `z = 140` and a 30 m wall over the 5 m
/// before `x = 200`, which make a crease where they meet.
fn walls() -> HeightGrid {
    let mut samples = vec![0.0f32; COLS * COLS];
    for iz in 0..COLS {
        for ix in 0..COLS {
            let (x, z) = (ix as f32 * SPACING, iz as f32 * SPACING);
            let mut h = 0.0f32;
            if z >= 140.0 {
                h = 40.0;
            }
            if x >= 200.0 && h < 30.0 {
                h = 30.0;
            }
            samples[iz * COLS + ix] = h;
        }
    }
    let frame = GridFrame {
        origin: [0.0, 0.0],
        spacing: SPACING,
        mirror_x: false,
        height_scale: regia_phys_core::geom::height::Scale::IDENTITY,
        ..GridFrame::default()
    };
    HeightGrid::new(frame, HeightInterp::Bilinear, COLS, COLS, samples).expect("grid")
}

#[test]
fn terrain_slide_leaves_zero_and_non_finite_velocity_alone() {
    let grid = walls();
    let ground = LayeredGround::new(&grid, None, LayeredGroundParams::default());
    let mut mover = TerrainWallSlide::default();
    let start = Vec3::new(160.0, 1.0, 137.0);
    let mut body = SlideBody {
        start,
        position: start,
        velocity: Vec3::ZERO,
        rest: None,
        speed_cap: 60.0,
    };
    let out = mover.slide(&ground, &mut body);
    assert_eq!(out.branch, SlideBranch::Clear);
    assert_eq!(body.position, start);
    assert_eq!(body.velocity, Vec3::ZERO);
    // A NaN velocity never tests as moving into the wall, so the move is left as it is.
    let end = start + Vec3::new(0.0, 0.0, 0.5);
    let mut body = SlideBody {
        start,
        position: end,
        velocity: Vec3::new(0.0, 0.0, f32::NAN),
        rest: None,
        speed_cap: 60.0,
    };
    let out = mover.slide(&ground, &mut body);
    assert_eq!(out.branch, SlideBranch::Clear);
    assert_eq!(body.position, end);
    // An infinite velocity can take any branch (its wall projection is not finite), but the bounded
    // bisections still return a finite position within the requested move, at the same height.
    for bad in [f32::INFINITY, f32::NEG_INFINITY] {
        let mut body = SlideBody {
            start,
            position: end,
            velocity: Vec3::new(0.0, 0.0, bad),
            rest: None,
            speed_cap: 60.0,
        };
        mover.slide(&ground, &mut body);
        let p = body.position;
        assert!(p.x.is_finite() && p.z.is_finite(), "{bad}: {p:?}");
        assert_eq!(p.y.to_bits(), end.y.to_bits(), "{bad}");
        assert!(len(p - start) <= 0.5 * (1.0 + 1e-5), "{bad}: {p:?}");
    }
}

/// Over random moves at two walls and their crease: `y` is untouched, the horizontal move is no
/// longer than the requested one, and the horizontal speed never grows.
#[test]
fn terrain_slide_never_lengthens_the_move_or_adds_speed() {
    let grid = walls();
    let ground = LayeredGround::new(&grid, None, LayeredGroundParams::default());
    let mut mover = TerrainWallSlide::default();
    let mut rng = Rng::new(0x6465_6765_6e32);
    let mut branches = [0u32; 4];
    for case in 0..20_000u32 {
        // Even cases anywhere near the walls; odd cases driven into the crease corner, where the
        // slide along one wall runs into the other.
        let (start, velocity) = if case % 2 == 0 {
            (
                Vec3::new(uni(&mut rng, 150.0, 205.0), 1.0, uni(&mut rng, 100.0, 145.0)),
                Vec3::new(uni(&mut rng, -80.0, 80.0), 0.0, uni(&mut rng, -80.0, 80.0)),
            )
        } else {
            (
                Vec3::new(uni(&mut rng, 188.0, 199.0), 1.0, uni(&mut rng, 128.0, 139.0)),
                Vec3::new(uni(&mut rng, 5.0, 80.0), 0.0, uni(&mut rng, 5.0, 80.0)),
            )
        };
        let position = start + velocity.scale(DT);
        let mut body = SlideBody {
            start,
            position,
            velocity,
            rest: None,
            speed_cap: 60.0,
        };
        let out = mover.slide(&ground, &mut body);
        branches[out.branch as usize] += 1;
        assert_eq!(
            body.position.y.to_bits(),
            position.y.to_bits(),
            "case {case}: y changed"
        );
        let flat = |v: Vec3| sqrt(v.x * v.x + v.z * v.z);
        let asked = flat(position - start);
        let moved = flat(body.position - start);
        assert!(
            moved <= asked * (1.0 + 1e-5) + 1e-5,
            "case {case}: moved {moved} > asked {asked}"
        );
        let (v0, v1) = (flat(velocity), flat(body.velocity));
        assert!(v1 <= v0 * (1.0 + 1e-5) + 1e-5, "case {case}: speed {v0} -> {v1}");
        assert!(
            body.position.x.is_finite() && body.position.z.is_finite(),
            "case {case}"
        );
        assert!(out.floor.is_finite(), "case {case}");
    }
    assert!(
        branches.iter().all(|&b| b >= 50),
        "branches not all reached: {branches:?}"
    );
}

// ---- mesh push and roof sweep --------------------------------------------------------------

/// A 1 m thick slab from `y0` over `[-h, h]^2`: walkable top, ceiling underneath, wall sides.
fn slab(y0: f32, h: f32) -> StaticTriSet {
    let y1 = y0 + 1.0;
    let floors = vec![
        [[-h, y1, -h], [-h, y1, h], [h, y1, h]],
        [[-h, y1, -h], [h, y1, h], [h, y1, -h]],
    ];
    let mut solid = vec![
        [[-h, y0, -h], [h, y0, -h], [h, y0, h]],
        [[-h, y0, -h], [h, y0, h], [-h, y0, h]],
    ];
    for (a, b) in [
        ([-h, -h], [h, -h]),
        ([h, -h], [h, h]),
        ([h, h], [-h, h]),
        ([-h, h], [-h, -h]),
    ] {
        solid.push([[a[0], y0, a[1]], [b[0], y0, b[1]], [b[0], y1, b[1]]]);
        solid.push([[a[0], y0, a[1]], [b[0], y1, b[1]], [a[0], y1, a[1]]]);
    }
    StaticTriSet::build(&floors, &solid, &[], LayeredGroundParams::default()).expect("slab")
}

#[test]
fn roof_sweep_zero_motion_and_non_finite_input() {
    let s = slab(10.0, 20.0);
    let mut scratch = Vec::new();
    for from in [Vec3::new(0.0, 5.0, 0.0), Vec3::new(0.0, 9.5, 0.0)] {
        let mut p = from;
        let mut v = Vec3::new(0.0, 3.0, 0.0);
        sweep_roofs(&s, from, &mut p, &mut v, &mut scratch);
        assert_eq!(p, from, "zero motion moved the body");
    }
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let from = Vec3::new(0.0, 5.0, 0.0);
        let mut p = Vec3::new(0.0, bad, 0.0);
        let mut v = Vec3::new(0.0, bad, 0.0);
        sweep_roofs(&s, from, &mut p, &mut v, &mut scratch);
        let mut p = Vec3::new(bad, 5.0, 0.0);
        push_out(&s, &mut p, &mut v, 0.5, 0.0, &mut scratch);
    }
}

/// Over random moves under, into and over a slab, the roof sweep never ends further from the start
/// than the requested move.
#[test]
fn roof_sweep_never_lengthens_the_move() {
    let s = slab(10.0, 20.0);
    let mut scratch = Vec::new();
    let mut rng = Rng::new(0x6465_6765_6e33);
    let mut stopped = 0u32;
    for case in 0..20_000u32 {
        let from = Vec3::new(
            uni(&mut rng, -25.0, 25.0),
            uni(&mut rng, 0.0, 14.0),
            uni(&mut rng, -25.0, 25.0),
        );
        let mut v = Vec3::new(
            uni(&mut rng, -600.0, 600.0),
            uni(&mut rng, -300.0, 900.0),
            uni(&mut rng, -600.0, 600.0),
        );
        let asked = v.scale(DT);
        let mut p = from + asked;
        let v_in = v;
        sweep_roofs(&s, from, &mut p, &mut v, &mut scratch);
        if p != from + asked {
            stopped += 1;
        }
        assert!(
            len(p - from) <= len(asked) * (1.0 + 1e-5) + 1e-5,
            "case {case}: {from:?} -> {p:?}"
        );
        assert!(
            len(v) <= len(v_in) * (1.0 + 1e-5) + 1e-5,
            "case {case}: {v_in:?} -> {v:?}"
        );
    }
    assert!(stopped >= 500, "too few roof stops: {stopped}");
}
