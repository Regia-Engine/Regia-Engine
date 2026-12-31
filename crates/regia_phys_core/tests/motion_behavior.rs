// SPDX-License-Identifier: MPL-2.0
//! Behavior tests for `regia_phys_core::motion` (ADR-14467) under the neutral Regia defaults.
//!
//! Three regressions a kinematic mover must not show, each driven through a small per-tick loop:
//!
//! - thin bodies tunnelling through thin props or each other inside one tick (swept contact);
//! - a fast body passing through a terrain wall, climbing it, or storing a speed it cannot use while
//!   pinned in a terrain crease (terrain wall slide, through the [`SlideMover`] trait);
//! - a fast rise crossing a thin roof, or a low ceiling pushing a body through its own support
//!   (mesh push-out and roof sweep).
//!
//! Plus `DetState` round trips and the neutral defaults of every tuning struct.

use regia_phys_core::collide::pool::{Geom, box_part};
use regia_phys_core::collide::sat::Supports;
use regia_phys_core::float::{det_max, det_min};
use regia_phys_core::geom::height::{GridFrame, HeightGrid, HeightInterp};
use regia_phys_core::geom::tris::{LayeredGroundParams, StaticTriSet};
use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::linalg::{Vec3, sqrt};
use regia_phys_core::motion::mesh_push::{push_out, sweep_roofs};
use regia_phys_core::motion::sweep::{SweepParams, Swept, swept_contact};
use regia_phys_core::motion::{
    CreaseRule, SlideBody, SlideBranch, SlideGround, SlideMover, TerrainWallParams, TerrainWallSlide,
};
use regia_phys_core::query::layered::LayeredGround;
use regia_phys_core::state::{DetReadLimits, DetStateError, from_bytes, restore, snapshot, to_bytes};
use regia_phys_core::types::Basis3;

const DT: f32 = 1.0 / 60.0;

fn hash_of<S: StateHash>(s: &S) -> u64 {
    let mut mix = Mix::new_raw(0x6d6f_7469_6f6e);
    s.hash_into(&mut mix);
    mix.finish()
}

fn block(centre: [f32; 3], half: [f32; 3]) -> Geom {
    Geom::parts(vec![box_part(&Basis3::IDENTITY, centre, half)])
}

/// Resolve `a`'s end of tick against a static `b`: back along the entry normal by the depth.
fn resolve(a: &Swept<'_>, b: &Swept<'_>) -> Option<(Vec3, Vec3)> {
    let mut supports = Supports::new(64);
    let (n, depth) = swept_contact(a, b, &mut supports, &SweepParams::default())?;
    Some((a.position - n.scale(depth), n))
}

// ---- swept contact -------------------------------------------------------------------------

#[test]
fn thin_hulls_cannot_cross_thin_props_at_any_tick_phase() {
    // A fin-like hull and a 10 cm prop: together thinner than one 40 m/s tick (67 cm).
    let craft = block([0.0; 3], [1.0, 1.0, 0.05]);
    let hull_prop = block([0.0, 5.0, 0.0], [5.0, 5.0, 0.05]);
    for phase in 0..16 {
        let z = -0.1 - (phase as f32 + 0.5) / 24.0;
        let start = Vec3::new(0.0, 1.0, z);
        let end = start + Vec3::new(0.0, 0.0, 40.0 * DT);
        // The hull front (z + 0.05) passes the prop back face (-0.05): every phase reaches the prop,
        // the later ones overlap it at the end of the tick and the earlier ones end past it.
        assert!(end.z > -0.1, "phase {phase}: the move must reach the prop");
        let a = Swept {
            start,
            position: end,
            geom: &craft,
            skip_in: None,
        };
        let b = Swept {
            start: Vec3::ZERO,
            position: Vec3::ZERO,
            geom: &hull_prop,
            skip_in: None,
        };
        let (at, n) = resolve(&a, &b).unwrap_or_else(|| panic!("phase {phase}: tunnelled"));
        assert!(n.z > 0.99, "phase {phase}: normal {n:?}");
        assert!(
            at.z <= -0.1 + 1e-3,
            "phase {phase}: resolved into the prop at {at:?}"
        );
        assert!(
            at.z >= start.z - 1e-4,
            "phase {phase}: pushed back behind the start {at:?}"
        );
    }
}

#[test]
fn thin_bodies_cannot_swap_sides_in_one_tick() {
    let craft = block([0.0; 3], [1.0, 1.0, 0.05]);
    let a_start = Vec3::new(0.0, 1.0, -0.3);
    let b_start = Vec3::new(0.0, 1.0, 0.3);
    let a = Swept {
        start: a_start,
        position: a_start + Vec3::new(0.0, 0.0, 40.0 * DT),
        geom: &craft,
        skip_in: None,
    };
    let b = Swept {
        start: b_start,
        position: b_start - Vec3::new(0.0, 0.0, 40.0 * DT),
        geom: &craft,
        skip_in: None,
    };
    let mut supports = Supports::new(64);
    let (n, depth) = swept_contact(&a, &b, &mut supports, &SweepParams::default()).expect("swap caught");
    assert!(n.z > 0.99 && depth > 0.0, "{n:?} {depth}");
    // Split the relative overshoot evenly: the two stay ordered along z.
    let (a_end, b_end) = (
        a.position - n.scale(depth * 0.5),
        b.position + n.scale(depth * 0.5),
    );
    assert!(a_end.z + 0.1 <= b_end.z + 1e-3, "{a_end:?} {b_end:?}");
}

#[test]
fn small_spheres_are_swept_and_corners_make_no_phantom_contact() {
    let prop = block([0.0, 5.0, 0.0], [5.0, 5.0, 0.05]);
    let still = |geom| Swept {
        start: Vec3::ZERO,
        position: Vec3::ZERO,
        geom,
        skip_in: None,
    };
    let travel = Vec3::new(0.0, 0.0, 40.0 * DT);
    // A 5 cm bead straight at the prop face.
    let bead = Geom::Sphere {
        offset: Vec3::ZERO,
        radius: 0.05,
    };
    let start = Vec3::new(0.0, 1.0, -0.3);
    let a = Swept {
        start,
        position: start + travel,
        geom: &bead,
        skip_in: None,
    };
    let (at, _) = resolve(&a, &still(&prop)).expect("bead caught");
    assert!(at.z < -0.08, "{at:?}");
    // A 0.5 m ball passing 0.57 m from the prop's top corner edge.
    let ball = Geom::Sphere {
        offset: Vec3::ZERO,
        radius: 0.5,
    };
    let start = Vec3::new(5.4, 10.4, -0.5);
    let a = Swept {
        start,
        position: start + travel,
        geom: &ball,
        skip_in: None,
    };
    assert!(resolve(&a, &still(&prop)).is_none(), "phantom corner contact");
    // Two beads: their combined diameter is under one tick of travel.
    let start = Vec3::new(0.0, 1.0, -0.3);
    let a = Swept {
        start,
        position: start + travel,
        geom: &bead,
        skip_in: None,
    };
    let other = Swept {
        start: Vec3::new(0.0, 1.0, 0.0),
        position: Vec3::new(0.0, 1.0, 0.0),
        geom: &bead,
        skip_in: None,
    };
    let (at, _) = resolve(&a, &other).expect("bead pair caught");
    assert!(at.z <= -0.1 + 1e-3, "{at:?}");
}

#[test]
fn a_sweep_passes_through_the_gap_between_model_parts() {
    let craft = block([0.0; 3], [1.0, 1.0, 0.05]);
    let gate = Geom::parts(vec![
        box_part(&Basis3::IDENTITY, [-3.1, 5.0, 0.0], [1.9, 5.0, 0.05]),
        box_part(&Basis3::IDENTITY, [3.1, 5.0, 0.0], [1.9, 5.0, 0.05]),
    ]);
    let start = Vec3::new(0.0, 1.0, -0.3);
    let a = Swept {
        start,
        position: start + Vec3::new(0.0, 0.0, 40.0 * DT),
        geom: &craft,
        skip_in: None,
    };
    let b = Swept {
        start: Vec3::ZERO,
        position: Vec3::ZERO,
        geom: &gate,
        skip_in: None,
    };
    assert!(resolve(&a, &b).is_none(), "the gap between the parts was closed");
}

// ---- terrain wall slide ----------------------------------------------------------------------

const COLS: usize = 64;
const SPACING: f32 = 5.0;

fn grid_of(height: impl Fn(f32, f32) -> f32) -> HeightGrid {
    let mut samples = vec![0.0f32; COLS * COLS];
    for iz in 0..COLS {
        for ix in 0..COLS {
            samples[iz * COLS + ix] = height(ix as f32 * SPACING, iz as f32 * SPACING);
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

/// A ground-hugging body: integrate, let `mover` stop it at terrain walls, then ride `hover` metres
/// over the floor it ends on. Thrust adds `push` per second along `want` up to `top` speed.
struct Rider {
    p: Vec3,
    v: Vec3,
    hover: f32,
}

impl Rider {
    fn tick<M: SlideMover, G: SlideGround>(&mut self, mover: &mut M, ground: &G) -> (f32, SlideBranch) {
        let start = self.p;
        let mut body = SlideBody {
            start,
            position: start + self.v.scale(DT),
            velocity: self.v,
            rest: None,
            speed_cap: 60.0,
        };
        let out = mover.slide(ground, &mut body);
        self.v = body.velocity;
        self.p = Vec3::new(body.position.x, out.floor + self.hover, body.position.z);
        (out.hit_speed, out.branch)
    }

    fn thrust(&mut self, dir: [f32; 2], top: f32) {
        let along = self.v.x * dir[0] + self.v.z * dir[1];
        let add = det_max(det_min(top - along, 30.0 * DT), 0.0);
        self.v.x += dir[0] * add;
        self.v.z += dir[1] * add;
    }
}

/// Flat ground at 0 with a 40 m terrain wall rising over the 5 m before `z = 140`.
fn wall_grid() -> HeightGrid {
    grid_of(|_, z| if z >= 140.0 { 40.0 } else { 0.0 })
}

#[test]
fn a_terrain_wall_stops_fast_motion_without_tunnelling_or_launch() {
    let grid = wall_grid();
    let ground = LayeredGround::new(&grid, None, LayeredGroundParams::default());
    let mut mover = TerrainWallSlide::default();
    let mut r = Rider {
        p: Vec3::new(160.0, 1.0, 110.0),
        v: Vec3::new(0.0, 0.0, 40.0),
        hover: 1.0,
    };
    let (mut hit, mut peak) = (0.0f32, 0.0f32);
    let (mut lo, mut hi) = (f32::MAX, f32::MIN);
    for tick in 0..600 {
        let (h, _) = r.tick(&mut mover, &ground);
        hit = det_max(hit, h);
        peak = det_max(peak, r.p.y);
        if tick >= 540 {
            lo = det_min(lo, r.p.y);
            hi = det_max(hi, r.p.y);
        }
        assert!(r.p.z < 135.5, "tick {tick}: through the wall at {:?}", r.p);
        r.thrust([0.0, 1.0], 40.0);
    }
    assert!(hit > 35.0 && hit < 41.0, "impact speed {hit}");
    assert!(peak < 2.5, "climbed the wall: {peak}");
    assert!(hi - lo < 0.05, "still moving on the face: {lo}..{hi}");
    let pinned = r.p;
    r.v = Vec3::new(0.0, 0.0, -20.0);
    for _ in 0..120 {
        r.tick(&mut mover, &ground);
    }
    assert!(r.p.z < pinned.z - 5.0, "cannot reverse away: {:?}", r.p);
}

#[test]
fn a_body_strafes_along_a_terrain_wall_while_pressing_into_it() {
    let grid = wall_grid();
    let ground = LayeredGround::new(&grid, None, LayeredGroundParams::default());
    let mut mover = TerrainWallSlide::default();
    let mut r = Rider {
        p: Vec3::new(100.0, 1.0, 134.8),
        v: Vec3::new(20.0, 0.0, 40.0),
        hover: 1.0,
    };
    let x0 = r.p.x;
    let mut slid = 0;
    for tick in 0..120 {
        let (_, branch) = r.tick(&mut mover, &ground);
        slid += u32::from(branch == SlideBranch::Slide);
        assert!(r.p.z < 135.2, "tick {tick}: {:?}", r.p);
        assert!(r.p.y < 2.0, "tick {tick}: {:?}", r.p);
        r.thrust([0.0, 1.0], 40.0);
        r.v.x = 20.0;
    }
    assert!(slid > 60, "slid on only {slid} ticks");
    assert!(r.p.x > x0 + 35.0, "did not slide: {:?}", r.p);
    assert!(r.v.x > 19.0, "{:?}", r.v);
}

/// A V of two steep faces with the open side toward `-z`: each face's tangent runs into the other.
fn pocket_grid() -> HeightGrid {
    grid_of(|x, z| if z + (x - 160.0).abs() >= 140.0 { 40.0 } else { 0.0 })
}

fn pin_in_pocket(rule: CreaseRule) -> (Vec3, f32, f32, Rider, TerrainWallSlide, HeightGrid) {
    let grid = pocket_grid();
    let mut mover = TerrainWallSlide {
        params: TerrainWallParams {
            crease_rule: rule,
            ..TerrainWallParams::default()
        },
        ..TerrainWallSlide::default()
    };
    let mut r = Rider {
        p: Vec3::new(161.0, 1.0, 100.0),
        v: Vec3::ZERO,
        hover: 1.0,
    };
    let (before, moved, fastest) = {
        let ground = LayeredGround::new(&grid, None, LayeredGroundParams::default());
        for _ in 0..480 {
            r.thrust([0.0, 1.0], 30.0);
            r.tick(&mut mover, &ground);
        }
        let before = r.p;
        let mut fastest = 0.0f32;
        for _ in 0..60 {
            r.thrust([0.0, 1.0], 30.0);
            r.tick(&mut mover, &ground);
            fastest = det_max(fastest, sqrt(r.v.x * r.v.x + r.v.z * r.v.z));
        }
        let (dx, dz) = (r.p.x - before.x, r.p.z - before.z);
        (before, sqrt(dx * dx + dz * dz), fastest)
    };
    (before, moved, fastest, r, mover, grid)
}

#[test]
fn a_body_pinned_in_a_terrain_crease_keeps_no_speed_it_cannot_use() {
    let (before, moved, fastest, mut r, mut mover, grid) = pin_in_pocket(CreaseRule::DrainAlong);
    assert!(r.p.z < 140.0, "through the apex: {:?}", r.p);
    assert!(before.z > 120.0, "never reached the apex: {before:?}");
    assert!(moved < 1.0, "the apex does not hold the body: moved {moved} m");
    assert!(
        fastest < moved + 1.0,
        "stored speed {fastest} m/s while moving {moved} m/s"
    );
    let ground = LayeredGround::new(&grid, None, LayeredGroundParams::default());
    let after = r.p;
    r.v = Vec3::ZERO;
    for _ in 0..60 {
        r.thrust([0.0, -1.0], 20.0);
        r.tick(&mut mover, &ground);
    }
    assert!(r.p.z < after.z - 5.0, "cannot back out: {:?} from {after:?}", r.p);
}

#[test]
fn keep_along_crease_rule_keeps_the_stored_speed_drain_along_removes() {
    let (_, _, drained, ..) = pin_in_pocket(CreaseRule::DrainAlong);
    let (_, _, kept, ..) = pin_in_pocket(CreaseRule::KeepAlong);
    assert!(kept >= drained, "keep {kept} drain {drained}");
}

// ---- mesh push-out and roof sweep ------------------------------------------------------------

fn quad_up(out: &mut Vec<[[f32; 3]; 3]>, y: f32, x0: f32, x1: f32, z0: f32, z1: f32) {
    out.push([[x0, y, z0], [x1, y, z1], [x1, y, z0]]);
    out.push([[x0, y, z0], [x0, y, z1], [x1, y, z1]]);
}

fn quad_down(out: &mut Vec<[[f32; 3]; 3]>, y: f32, x0: f32, x1: f32, z0: f32, z1: f32) {
    out.push([[x0, y, z0], [x1, y, z0], [x1, y, z1]]);
    out.push([[x0, y, z0], [x1, y, z1], [x0, y, z1]]);
}

/// A slab from `y0` to `y1` over the square `[-h, h]^2`: top face walkable, bottom face a ceiling,
/// side faces solid walls.
fn slab(y0: f32, y1: f32, h: f32) -> StaticTriSet {
    let (mut floors, mut solid) = (Vec::new(), Vec::new());
    quad_up(&mut floors, y1, -h, h, -h, h);
    quad_down(&mut solid, y0, -h, h, -h, h);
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
fn roof_sweep_catches_steep_overhangs_and_keeps_tangential_motion() {
    // Downward faces on y = 10 - 2x: too steep to be a walkable ceiling, but crossing them upward in
    // one tick must still stop the head below the surface.
    let roof = [
        [[-30.0, 70.0, -30.0], [30.0, -50.0, -30.0], [30.0, -50.0, 30.0]],
        [[-30.0, 70.0, -30.0], [30.0, -50.0, 30.0], [-30.0, 70.0, 30.0]],
    ];
    let s = StaticTriSet::build(&roof, &[], &[], LayeredGroundParams::default()).expect("overhang");
    let head = s.params().head_clearance;
    let mut p = Vec3::new(0.0, 30.0, 1.0);
    let mut v = Vec3::new(0.0, 1800.0, 60.0);
    sweep_roofs(&s, Vec3::ZERO, &mut p, &mut v, &mut Vec::new());
    assert!(p.y + head <= 10.0 - 2.0 * p.x + 1e-4, "crossed roof: {p:?}");
    assert!(p.x < -1.0, "motion along the sloping ceiling was lost: {p:?}");
    assert!((p.z - 1.0).abs() < 1e-5, "sideways motion was lost: {p:?}");
    assert!(
        2.0 * v.x + v.y <= 1e-3,
        "velocity still points into the roof: {v:?}"
    );
    assert_eq!(v.z, 60.0);
    // A body already above this one-sided roof is not pulled back under it.
    let from = Vec3::new(0.0, 20.0, 0.0);
    let mut p = Vec3::new(0.0, 25.0, 1.0);
    let expected = p;
    sweep_roofs(&s, from, &mut p, &mut v, &mut Vec::new());
    assert_eq!(p, expected);
}

#[test]
fn a_fast_rise_cannot_cross_a_thin_roof_and_a_teleport_above_stays_above() {
    let roof = 10.0;
    let s = slab(roof, roof + 1.0, 20.0);
    let head = s.params().head_clearance;
    let from = Vec3::new(0.0, roof - 2.0, 0.0);
    let mut v = Vec3::new(0.0, 300.0, 0.0);
    let mut p = from + v.scale(DT);
    assert!(p.y > roof + 1.0, "the move must cross the whole shell");
    sweep_roofs(&s, from, &mut p, &mut v, &mut Vec::new());
    assert!(p.y <= roof - head + 1e-3, "crossed the roof: {p:?}");
    assert!(v.y <= 1e-3, "{v:?}");
    let from = Vec3::new(0.0, roof + 5.0, 0.0);
    let mut p = from + Vec3::new(0.0, 0.1, 0.0);
    let expected = p;
    sweep_roofs(&s, from, &mut p, &mut Vec3::new(0.0, 6.0, 0.0), &mut Vec::new());
    assert_eq!(p, expected, "a body placed on top was pulled under the roof");
}

#[test]
fn a_low_ceiling_holds_against_sustained_lift_and_keeps_horizontal_motion() {
    let roof = 2.8;
    let s = slab(roof, 3.0, 20.0);
    let head = s.params().head_clearance;
    let mut scratch = Vec::new();
    let mut p = Vec3::new(0.0, 0.1, 0.0);
    let mut v = Vec3::ZERO;
    let step = |p: &mut Vec3, v: &mut Vec3, scratch: &mut Vec<u32>| {
        v.y += 30.0 * DT;
        let from = *p;
        *p = from + v.scale(DT);
        sweep_roofs(&s, from, p, v, scratch);
        push_out(&s, p, v, 0.6, 0.0, scratch);
        if p.y < 0.0 {
            p.y = 0.0;
            v.y = det_max(v.y, 0.0);
        }
    };
    for tick in 0..600 {
        step(&mut p, &mut v, &mut scratch);
        assert!(
            p.y <= roof - head + 1e-3,
            "lift crossed the roof at {tick}: {p:?}"
        );
        assert!(p.y >= 0.0, "pushed through the floor at {tick}: {p:?}");
    }
    for _ in 0..300 {
        v.z = 10.0;
        step(&mut p, &mut v, &mut scratch);
        if p.z < 20.0 {
            assert!(p.y <= roof - head + 1e-3, "crossed the roof while leaving: {p:?}");
        }
    }
    assert!(p.z > 25.0, "roof contact stopped the drive out: {p:?}");
}

#[test]
fn a_low_scenery_ceiling_cannot_push_a_body_through_its_support() {
    let (mut floors, mut solid) = (Vec::new(), Vec::new());
    quad_down(&mut solid, 0.3, -20.0, 20.0, -20.0, 20.0);
    // A buried floor far below makes a lost support visible.
    quad_up(&mut floors, -60.0, -20.0, 20.0, -20.0, 20.0);
    let s = StaticTriSet::build(&floors, &solid, &[], LayeredGroundParams::default()).expect("scenery");
    let mut scratch = Vec::new();
    let mut p = Vec3::new(0.0, 0.1, 0.0);
    let mut v = Vec3::new(0.0, 0.0, 10.0);
    for tick in 0..300 {
        p += v.scale(DT);
        p.y = 0.1;
        push_out(&s, &mut p, &mut v, 0.6, 0.0, &mut scratch);
        assert!(p.y >= -1e-3, "lost the terrain support at {tick}: {p:?}");
        v.z = 10.0;
    }
    assert!(p.z > 25.0, "the scenery stopped the drive out: {p:?}");
}

#[test]
fn a_wall_stops_a_pressing_body_at_its_radius_and_keeps_motion_along_it() {
    let mut solid = Vec::new();
    for (a, b) in [([-10.0, 5.0], [10.0, 5.0]), ([10.0, 5.0], [-10.0, 5.0])] {
        solid.push([[a[0], 0.0, a[1]], [b[0], 0.0, b[1]], [b[0], 4.0, b[1]]]);
        solid.push([[a[0], 0.0, a[1]], [b[0], 4.0, b[1]], [a[0], 4.0, a[1]]]);
    }
    let s = StaticTriSet::build(&[], &solid, &[], LayeredGroundParams::default()).expect("wall");
    let r = 0.6;
    let mut scratch = Vec::new();
    let mut p = Vec3::new(-6.0, 0.0, 0.0);
    let mut v = Vec3::ZERO;
    for tick in 0..120 {
        v = Vec3::new(5.0, 0.0, 10.0);
        p += v.scale(DT);
        push_out(&s, &mut p, &mut v, r, 0.0, &mut scratch);
        assert!(p.z <= 5.0 - r + 1e-3, "tick {tick}: through the wall {p:?}");
    }
    assert!(v.z.abs() < 1e-4, "velocity still points into the wall: {v:?}");
    assert!(p.x > 3.0, "lost the motion along the wall: {p:?}");
}

// ---- state and defaults ----------------------------------------------------------------------

#[test]
fn defaults_are_the_neutral_regia_values() {
    assert_eq!(TerrainWallParams::default(), TerrainWallParams::REGIA);
    assert_eq!(SweepParams::default(), SweepParams::REGIA);
    let p = TerrainWallParams::default();
    assert_eq!(p.slide_rise, 0.0, "a slide may not climb by default");
    assert_eq!(p.along_face_loss, 0.0, "no rubbing loss by default");
    assert_eq!(p.crease_rule, CreaseRule::DrainAlong);
    assert_eq!(TerrainWallSlide::default().params, TerrainWallParams::REGIA);
}

#[test]
fn tuning_state_round_trips_and_hashes_by_value() {
    let tuned = TerrainWallParams {
        wall_normal_y: 0.6,
        slide_rise: 0.2,
        slide_turn: 3.0,
        along_face_loss: 0.05,
        bisect: [12, 10, 14],
        crease_rule: CreaseRule::KeepAlong,
        ..TerrainWallParams::default()
    };
    let bytes = snapshot(&tuned, 7).expect("save");
    let (tick, back): (u64, TerrainWallParams) = restore(&bytes).expect("load");
    assert_eq!((tick, back), (7, tuned));
    assert_eq!(hash_of(&back), hash_of(&tuned));
    assert_ne!(hash_of(&tuned), hash_of(&TerrainWallParams::default()));

    let slide = TerrainWallSlide {
        params: tuned,
        ..TerrainWallSlide::default()
    };
    let (_, back): (u64, TerrainWallSlide) = restore(&snapshot(&slide, 1).expect("save")).expect("load");
    assert_eq!(back, slide);
    assert_eq!(hash_of(&back), hash_of(&slide));

    let sweep = SweepParams {
        face_slack: 2e-4,
        min_travel2: 1e-8,
    };
    let (_, back): (u64, SweepParams) = restore(&snapshot(&sweep, 3).expect("save")).expect("load");
    assert_eq!(back, sweep);
    assert_ne!(hash_of(&sweep), hash_of(&SweepParams::default()));

    // An unknown crease rule byte is refused, not mapped to a default. The unframed body is used so
    // the frame's body hash does not reject the edit first.
    let plain = to_bytes(&TerrainWallParams::default()).expect("save");
    let flipped = to_bytes(&TerrainWallParams {
        crease_rule: CreaseRule::KeepAlong,
        ..TerrainWallParams::default()
    })
    .expect("save");
    assert_eq!(plain.len(), flipped.len());
    let at = plain
        .iter()
        .zip(&flipped)
        .position(|(a, b)| a != b)
        .expect("the rule byte differs");
    assert_eq!(plain.iter().zip(&flipped).filter(|(a, b)| a != b).count(), 1);
    let mut bad = plain.clone();
    bad[at] = 9;
    let err = from_bytes::<TerrainWallParams>(&bad, DetReadLimits::DEFAULT).expect_err("bad rule loaded");
    assert!(matches!(err, DetStateError::BadValue { .. }), "{err:?}");
    let back: TerrainWallParams = from_bytes(&flipped, DetReadLimits::DEFAULT).expect("load");
    assert_eq!(back.crease_rule, CreaseRule::KeepAlong);
}
