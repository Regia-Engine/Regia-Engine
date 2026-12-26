// SPDX-License-Identifier: MPL-2.0
//! Differential oracle for `regia_phys_core::motion::terrain_slide` (ADR-14467).
//!
//! Module `source` holds a verbatim test-only copy of the reference terrain wall slide block and the
//! ground normal it uses, wrapped in a function whose locals stand in for the surrounding step's
//! state (start position, rest height, speed cap). Both sides read the same Regia
//! `LayeredGround` over a bilinear height grid with cliffs, creases and crater rims, so only the
//! slide logic is under comparison.
//!
//! Every test feeds seeded inputs from `tests/support/rng.rs` (at least 10 000 cases) through both
//! `source` and `regia_phys_core::motion::terrain_slide` using [`partner_fixture`] parameters and
//! checks every output by `to_bits`.
//!
//! One documented exception: where a float `max` returns a zero, std picks a host-dependent zero sign
//! while `regia_phys_core::float` returns canonical `+0.0`.

#[path = "support/rng.rs"]
mod rng;

use regia_phys_core::det_math::{DetMath, PortableTrig};
use regia_phys_core::float::{det_clamp, det_min};
use regia_phys_core::geom::height::{GridFrame, HeightGrid, HeightInterp};
use regia_phys_core::geom::tris::{LayeredGroundParams, StaticTriSet};
use regia_phys_core::linalg::{Vec3, sqrt};
use regia_phys_core::motion::terrain_slide::terrain_wall_slide;
use regia_phys_core::motion::{CreaseRule, SlideBody, SlideBranch, SlideGround, TerrainWallParams};
use regia_phys_core::query::layered::LayeredGround;
use rng::Rng;

/// Parameter fixture reproducing the reference slide bit for bit.
fn partner_fixture() -> TerrainWallParams {
    TerrainWallParams {
        wall_normal_y: 0.5,
        slide_rise: 0.25,
        slide_turn: 2.0,
        along_face_loss: 0.1,
        bisect: [16, 12, 16],
        crease_rule: CreaseRule::DrainAlong,
        limit_slack: 1e-4,
        limit_rel: 4.0 * f32::EPSILON,
        min_travel: 1e-6,
    }
}

#[allow(
    dead_code,
    unused_assignments,
    unused_mut,
    unused_variables,
    clippy::all,
    clippy::disallowed_methods,
    reason = "verbatim reference copy under differential comparison (ADR-14467)"
)]
#[rustfmt::skip]
mod source {
    pub const TERRAIN_WALL_NORMAL_Y: f32 = 0.5;
    pub const SLIDE_RISE: f32 = 0.25;
    pub const SLIDE_TURN: f32 = 2.0;
    pub const TERRAIN_WALL_FRICTION: f32 = 0.1;

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct Vec3 {
        pub x: f32,
        pub y: f32,
        pub z: f32,
    }

    impl Vec3 {
        pub const fn new(x: f32, y: f32, z: f32) -> Vec3 {
            Vec3 { x, y, z }
        }
    }

    /// The ground queries the slide reads.
    pub trait Floors {
        fn floor(&self, p: Vec3) -> (f32, (f32, f32));
        fn floor_after_motion(&self, from: Vec3, to: Vec3) -> (f32, (f32, f32));
        fn floor_and_tilt_after_motion(&self, from: Vec3, to: Vec3) -> (f32, (f32, f32), (f32, f32));
    }

    pub struct Ground;

    impl Ground {
        pub fn normal(gradient: (f32, f32)) -> Vec3 {
            let inv = 1.0 / (1.0 + gradient.0 * gradient.0 + gradient.1 * gradient.1).sqrt();
            Vec3::new(-gradient.0 * inv, inv, -gradient.1 * inv)
        }
    }

    #[derive(Default)]
    pub struct GroundHit {
        pub terrain: f32,
    }

    pub struct Transform { pub position: Vec3 }
    pub struct Hover { pub jumping: bool, pub thrown: bool }
    pub struct Params { pub altitude: f32, pub veloc_strafe: f32 }
    pub struct Tuning { pub slide_normal_y: f32 }

    pub struct Out {
        pub pos: Vec3,
        pub v: Vec3,
        pub hit: f32,
        pub height: f32,
        pub grad: (f32, f32),
        pub tilt_grad: (f32, f32),
    }

    /// The slide block with its surrounding state passed in: `flying` selects the rest-height floor
    /// (`pos.y - altitude`), `limit_f` is the speed cap.
    pub fn slide<G: Floors>(
        g_in: &G,
        start: Vec3,
        pos: Vec3,
        v: Vec3,
        flying: bool,
        altitude: f32,
        limit_f: f32,
    ) -> Out {
        let ground = Some(g_in);
        let transform = Transform { position: start };
        let hover = Hover { jumping: flying, thrown: false };
        let in_range = true;
        let p = Params { altitude, veloc_strafe: 0.0 };
        let tuning = Tuning { slide_normal_y: 1.0 };
        let mut pos = pos;
        let mut v = v;

    let mut hit = GroundHit::default();
    let (mut height, mut grad, mut tilt_grad) = match ground {
        Some(g) => g.floor_and_tilt_after_motion(transform.position, pos),
        None => (0.0, (0.0, 0.0), (0.0, 0.0)),
    };
    let wall_normal = Ground::normal(grad);
    if let Some(g) = ground
        && wall_normal.y < TERRAIN_WALL_NORMAL_Y.min(tuning.slide_normal_y)
        && grad.0 * v.x + grad.1 * v.z > 0.0
    {
        let flying = hover.jumping || hover.thrown || !in_range;
        let rest = if flying { pos.y - p.altitude } else { f32::MIN };
        let floor_limit = g.floor(transform.position).0.max(rest);
        if height > floor_limit {
            let start = transform.position;
            let (dx, dz) = (pos.x - start.x, pos.z - start.z);
            let (mut lo, mut hi) = (0.0f32, 1.0f32);
            for _ in 0..16 {
                let t = (lo + hi) * 0.5;
                let q = Vec3::new(start.x + dx * t, pos.y, start.z + dz * t);
                if g.floor_after_motion(start, q).0 <= floor_limit {
                    lo = t;
                } else {
                    hi = t;
                }
            }
            pos.x = start.x + dx * lo;
            pos.z = start.z + dz * lo;
            let across = (wall_normal.x * wall_normal.x + wall_normal.z * wall_normal.z).sqrt();
            let (nx, nz) = (wall_normal.x / across, wall_normal.z / across);
            let into_wall = v.x * nx + v.z * nz;
            hit.terrain = (-into_wall).max(0.0);
            v.x -= nx * into_wall;
            v.z -= nz * into_wall;
            let along = (v.x * v.x + v.z * v.z).sqrt();
            if along > 1e-6 && hit.terrain > 0.0 {
                let keep = 1.0 - (TERRAIN_WALL_FRICTION * hit.terrain).min(along) / along;
                v.x *= keep;
                v.z *= keep;
            }
            let cap = limit_f.max(p.veloc_strafe);
            let flat = (v.x * v.x + v.z * v.z).sqrt();
            if flat > cap {
                v.x *= cap / flat;
                v.z *= cap / flat;
            }
            let (tx, tz) = (dx * (1.0 - lo), dz * (1.0 - lo));
            let normal_travel = tx * nx + tz * nz;
            let (tx, tz) = (tx - nx * normal_travel, tz - nz * normal_travel);
            let slide = Vec3::new(pos.x + tx, pos.y, pos.z + tz);
            let slide_limit = floor_limit + 1e-4 + 4.0 * f32::EPSILON * floor_limit.abs();
            let len = (tx * tx + tz * tz).sqrt();
            let climb = SLIDE_RISE * len;
            let fits = |q: Vec3, t: f32| g.floor_after_motion(start, q).0 <= slide_limit + climb * t;
            let ground_limit = g.floor(start).0 + 1e-4;
            let fits_ground = |q: Vec3| {
                let (sx, sz) = (q.x - pos.x, q.z - pos.z);
                let travel = (sx * sx + sz * sz).sqrt();
                g.floor_after_motion(start, q).0 <= ground_limit + SLIDE_RISE * travel
            };
            let turned_motion = |k: f32| {
                let out = k * SLIDE_TURN;
                let scale = 1.0 / (1.0 + out * out);
                ((tx + nx * out * len) * scale, (tz + nz * out * len) * scale)
            };
            let turned = |k: f32| {
                let (sx, sz) = turned_motion(k);
                Vec3::new(pos.x + sx, pos.y, pos.z + sz)
            };
            if fits(slide, 1.0) {
                pos = slide;
            } else if len > 1e-6 && fits_ground(turned(1.0)) {
                let (mut lo, mut hi) = (0.0f32, 1.0f32);
                for _ in 0..12 {
                    let k = (lo + hi) * 0.5;
                    if fits_ground(turned(k)) {
                        hi = k;
                    } else {
                        lo = k;
                    }
                }
                let next = turned(hi);
                let (sx, sz) = turned_motion(hi);
                let along = (v.x * tx + v.z * tz) / (len * len);
                v.x = sx * along;
                v.z = sz * along;
                pos = next;
            } else {
                let (mut lo, mut hi) = (0.0f32, 1.0f32);
                for _ in 0..16 {
                    let t = (lo + hi) * 0.5;
                    let q = Vec3::new(pos.x + tx * t, pos.y, pos.z + tz * t);
                    if fits(q, t) {
                        lo = t;
                    } else {
                        hi = t;
                    }
                }
                pos.x += tx * lo;
                pos.z += tz * lo;
                if len > 1e-6 {
                    let (ux, uz) = (tx / len, tz / len);
                    let along = v.x * ux + v.z * uz;
                    if along > 0.0 {
                        let lost = along * (1.0 - lo);
                        v.x -= ux * lost;
                        v.z -= uz * lost;
                    }
                }
            }
            (height, grad, tilt_grad) = g.floor_and_tilt_after_motion(transform.position, pos);
        }
    }

        Out { pos, v, hit: hit.terrain, height, grad, tilt_grad }
    }
}

/// The reference queries answered by the Regia layered ground both sides share.
struct Adapt<'a, G: SlideGround>(&'a G);

fn ra(v: source::Vec3) -> [f32; 3] {
    [v.x, v.y, v.z]
}

impl<G: SlideGround> source::Floors for Adapt<'_, G> {
    fn floor(&self, p: source::Vec3) -> (f32, (f32, f32)) {
        let (h, g) = self.0.floor(ra(p));
        (h, (g[0], g[1]))
    }

    fn floor_after_motion(&self, from: source::Vec3, to: source::Vec3) -> (f32, (f32, f32)) {
        let (h, g) = self.0.floor_after_motion(ra(from), ra(to));
        (h, (g[0], g[1]))
    }

    fn floor_and_tilt_after_motion(
        &self,
        from: source::Vec3,
        to: source::Vec3,
    ) -> (f32, (f32, f32), (f32, f32)) {
        let (h, g, t) = self.0.floor_and_tilt_after_motion(ra(from), ra(to));
        (h, (g[0], g[1]), (t[0], t[1]))
    }
}

fn sv(v: Vec3) -> source::Vec3 {
    source::Vec3::new(v.x, v.y, v.z)
}

fn bits_match_zero_safe(port: f32, orig: f32) -> bool {
    port.to_bits() == orig.to_bits() || (port.to_bits() == 0 && orig == 0.0)
}

/// A wall line on the terrain: points `p` with `dot(p - at, n) > 0` are on the high side.
struct Wall {
    at: [f32; 2],
    n: [f32; 2],
}

fn sin_cos(a: f32) -> (f32, f32) {
    (DetMath::sin(&PortableTrig, a), DetMath::cos(&PortableTrig, a))
}

const COLS: usize = 96;
const SPACING: f32 = 2.0;

/// Low rolling ground with straight cliffs (some meeting in creases), a crater rim and a ridge.
fn cliff_grid(rng: &mut Rng) -> (HeightGrid, Vec<Wall>) {
    let mut walls = Vec::new();
    for _ in 0..4 {
        let angle = rng.f32() * std::f32::consts::TAU;
        let (s, c) = sin_cos(angle);
        let at = [30.0 + rng.f32() * 130.0, 30.0 + rng.f32() * 130.0];
        walls.push((
            Wall { at, n: [c, s] },
            6.0 + rng.f32() * 30.0,
            0.3 + rng.f32() * 2.5,
        ));
    }
    let crater = [60.0 + rng.f32() * 70.0, 60.0 + rng.f32() * 70.0];
    let crater_r = 12.0 + rng.f32() * 15.0;
    let mut samples = vec![0.0f32; COLS * COLS];
    for iz in 0..COLS {
        for ix in 0..COLS {
            let (x, z) = (ix as f32 * SPACING, iz as f32 * SPACING);
            let mut h = 2.0 * sin_cos(x * 0.05).0 * sin_cos(z * 0.04).1 + rng.f32() * 0.3;
            for (w, rise, width) in &walls {
                let side = (x - w.at[0]) * w.n[0] + (z - w.at[1]) * w.n[1];
                // A cliff `rise` metres high over `width` metres, half-planes clipped at 40 m away.
                if side > 0.0 && side < 40.0 {
                    h += rise * det_min(side / width, 1.0);
                }
            }
            let (cx, cz) = (x - crater[0], z - crater[1]);
            let d = sqrt(cx * cx + cz * cz);
            if (d - crater_r).abs() < 3.0 {
                h += 18.0 * (1.0 - (d - crater_r).abs() / 3.0);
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
    let grid = HeightGrid::new(frame, HeightInterp::Bilinear, COLS, COLS, samples).expect("cliff grid");
    let mut lines: Vec<Wall> = walls.into_iter().map(|(w, _, _)| w).collect();
    // The crater rim as eight inward-facing approach lines.
    for k in 0..8 {
        let (s, c) = sin_cos(k as f32 * std::f32::consts::FRAC_PI_4);
        lines.push(Wall {
            at: [crater[0] + c * (crater_r - 3.0), crater[1] + s * (crater_r - 3.0)],
            n: [c, s],
        });
    }
    (grid, lines)
}

#[test]
fn oracle_terrain_wall_slide() {
    let mut rng = Rng::new(0x0d40_0101);
    let params = partner_fixture();
    let mut branches = [0usize; 4];
    let mut case = 0usize;
    for map in 0..8 {
        let (grid, walls) = cliff_grid(&mut rng);
        let ground: LayeredGround<'_, HeightGrid, StaticTriSet> =
            LayeredGround::new(&grid, None, LayeredGroundParams::default());
        let adapt = Adapt(&ground);
        for _ in 0..2_000 {
            let w = &walls[(rng.next_u32() as usize) % walls.len()];
            let tangent = [-w.n[1], w.n[0]];
            let back = 0.2 + rng.f32() * 4.0;
            let along = (rng.f32() * 2.0 - 1.0) * 20.0;
            let sx = det_clamp(w.at[0] - w.n[0] * back + tangent[0] * along, 4.0, 186.0);
            let sz = det_clamp(w.at[1] - w.n[1] * back + tangent[1] * along, 4.0, 186.0);
            // Headings from square-on to nearly parallel, both ways along the wall, and a few away.
            let turn = (rng.f32() * 2.0 - 1.0) * if case.is_multiple_of(9) { 3.1 } else { 1.45 };
            let (ts, tc) = sin_cos(turn);
            let dir = [w.n[0] * tc + tangent[0] * ts, w.n[1] * tc + tangent[1] * ts];
            let speed = 2.0 + rng.f32() * 60.0;
            let dt = (1.0 + (rng.next_u32() % 4) as f32) / 60.0;
            let (floor0, _) = ground.floor([sx, 0.0, sz]);
            let hover = 0.5 + rng.f32() * 3.0;
            let start = Vec3::new(sx, floor0 + hover, sz);
            let v = Vec3::new(dir[0] * speed, (rng.f32() - 0.5) * 4.0, dir[1] * speed);
            let pos = Vec3::new(start.x + v.x * dt, start.y + v.y * dt, start.z + v.z * dt);
            let flying = case.is_multiple_of(4);
            let altitude = 0.5 + rng.f32() * 6.0;
            let cap = 5.0 + rng.f32() * 50.0;

            let mut body = SlideBody {
                start,
                position: pos,
                velocity: v,
                rest: flying.then_some(pos.y - altitude),
                speed_cap: cap,
            };
            let out = terrain_wall_slide(&ground, &mut body, &params);
            let src = source::slide(&adapt, sv(start), sv(pos), sv(v), flying, altitude, cap);

            let pairs = [
                (body.position.x, src.pos.x),
                (body.position.y, src.pos.y),
                (body.position.z, src.pos.z),
                (body.velocity.x, src.v.x),
                (body.velocity.y, src.v.y),
                (body.velocity.z, src.v.z),
                (out.hit_speed, src.hit),
                (out.floor, src.height),
                (out.gradient[0], src.grad.0),
                (out.gradient[1], src.grad.1),
                (out.tilt[0], src.tilt_grad.0),
                (out.tilt[1], src.tilt_grad.1),
            ];
            for (k, (p, s)) in pairs.iter().enumerate() {
                assert!(
                    bits_match_zero_safe(*p, *s),
                    "map {map} case {case} output {k}: port {p} source {s} ({:?})",
                    out.branch
                );
            }
            branches[match out.branch {
                SlideBranch::Clear => 0,
                SlideBranch::Slide => 1,
                SlideBranch::Turn => 2,
                SlideBranch::Crease => 3,
            }] += 1;
            case += 1;
        }
    }
    println!("terrain slide branches clear/slide/turn/crease: {branches:?}");
    assert!(case >= 10_000);
    for (k, n) in branches.iter().enumerate() {
        assert!(*n >= 100, "branch {k} exercised only {n} times: {branches:?}");
    }
}
