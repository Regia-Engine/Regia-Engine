// SPDX-License-Identifier: MPL-2.0
//! Strict and Fast goldens for `regia_phys_core::motion` (ADR-14467).
//!
//! Each scenario runs fixed seeded inputs in both [`Mode::Strict`] and [`Mode::Fast`], asserts both
//! modes produce the exact same hash, and checks the hash against a locked constant. Every test
//! prints one `PLATFORM LEGS:` line so x86-64, aarch64 and downstream platform legs can be compared
//! from test logs.

#[path = "support/rng.rs"]
mod rng;

use regia_phys_core::collide::pool::{Geom, box_part};
use regia_phys_core::collide::sat::Supports;
use regia_phys_core::det_math::Mode;
use regia_phys_core::geom::height::{GridFrame, HeightGrid, HeightInterp};
use regia_phys_core::geom::tris::{LayeredGroundParams, StaticTriSet};
use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::linalg::Vec3;
use regia_phys_core::motion::mesh_push::{push_out, sweep_roofs};
use regia_phys_core::motion::sweep::{SweepParams, Swept, sphere_entry, swept_contact};
use regia_phys_core::motion::{SlideBody, SlideMover, TerrainWallParams, TerrainWallSlide};
use regia_phys_core::portable::sin_cos_small;
use regia_phys_core::query::layered::LayeredGround;
use regia_phys_core::types::Basis3;
use rng::Rng;

const TAG: u64 = u64::from_le_bytes(*b"RGMOTGLD");

// Locked on x86-64 Linux and verified bit-identical on aarch64 under qemu-user.
const LOCKED_SWEEP: u64 = 0x9b5a_3625_bd62_cf09;
const LOCKED_TERRAIN_SLIDE: u64 = 0xb3b6_7d4e_c094_2aa7;
const LOCKED_MESH_PUSH: u64 = 0x0054_3885_5e39_9edd;

const DT: f32 = 1.0 / 60.0;

fn signed(rng: &mut Rng, span: f32) -> f32 {
    (rng.f32() * 2.0 - 1.0) * span
}

fn rand_vec(rng: &mut Rng, span: f32) -> Vec3 {
    Vec3::new(signed(rng, span), signed(rng, span), signed(rng, span))
}

fn rand_basis(rng: &mut Rng) -> Basis3 {
    let (sy, cy) = sin_cos_small(signed(rng, 0.7));
    let (sp, cp) = sin_cos_small(signed(rng, 0.4));
    Basis3 {
        right: Vec3::new(cy, 0.0, -sy),
        up: Vec3::new(-sy * sp, cp, -cy * sp),
        front: Vec3::new(sy * cp, sp, cy * cp),
    }
}

fn mix_vec(mix: &mut Mix, v: Vec3) {
    mix.f32(v.x);
    mix.f32(v.y);
    mix.f32(v.z);
}

fn mix_contact(mix: &mut Mix, c: Option<(Vec3, f32)>) {
    match c {
        None => mix.u64(0),
        Some((n, d)) => {
            mix.u64(1);
            mix_vec(mix, n);
            mix.f32(d);
        }
    }
}

fn rand_geom(rng: &mut Rng) -> Geom {
    if rng.chance(0.3) {
        return Geom::Sphere {
            offset: rand_vec(rng, 0.3),
            radius: 0.05 + rng.f32() * 1.5,
        };
    }
    let count = 1 + (rng.next_u32() % 3) as usize;
    let parts = (0..count)
        .map(|_| {
            let c = rand_vec(rng, 1.5);
            let half = [
                0.03 + rng.f32() * 1.5,
                0.03 + rng.f32() * 1.5,
                0.03 + rng.f32() * 1.5,
            ];
            box_part(&rand_basis(rng), [c.x, c.y, c.z], half)
        })
        .collect();
    Geom::parts(parts)
}

fn run_sweep(mode: Mode) -> u64 {
    let _fp = mode.enter_step();
    let mut rng = Rng::new(0x5357_4545_5031);
    let mut mix = Mix::new_raw(TAG ^ 1);
    let params = SweepParams::default();
    let mut supports = Supports::new(64);
    for _ in 0..3000 {
        let ga = rand_geom(&mut rng);
        let gb = rand_geom(&mut rng);
        let a_start = rand_vec(&mut rng, 4.0);
        let b_start = rand_vec(&mut rng, 4.0);
        let a = Swept {
            start: a_start,
            position: a_start + rand_vec(&mut rng, 6.0),
            geom: &ga,
            skip_in: None,
        };
        let b = Swept {
            start: b_start,
            position: b_start + rand_vec(&mut rng, 2.0),
            geom: &gb,
            skip_in: rng.chance(0.1).then(|| b_start + rand_vec(&mut rng, 1.0)),
        };
        supports.clear();
        mix_contact(&mut mix, swept_contact(&a, &b, &mut supports, &params));
        let q = rand_vec(&mut rng, 3.0);
        let d = rand_vec(&mut rng, 5.0);
        match sphere_entry(q, d, 0.2 + rng.f32() * 1.5) {
            None => mix.u64(0),
            Some((t, n)) => {
                mix.f32(t);
                mix_vec(&mut mix, n);
            }
        }
    }
    mix.finish()
}

const COLS: usize = 48;

fn rough_grid(rng: &mut Rng) -> HeightGrid {
    let mut samples = vec![0.0f32; COLS * COLS];
    for (i, s) in samples.iter_mut().enumerate() {
        let (ix, iz) = (i % COLS, i / COLS);
        let ridge = if (ix + iz) % 11 < 2 { 12.0 } else { 0.0 };
        let cliff = if iz >= 30 { 25.0 } else { 0.0 };
        *s = ridge + cliff + rng.f32() * 3.0;
    }
    let frame = GridFrame {
        origin: [0.0, 0.0],
        spacing: 4.0,
        mirror_x: false,
        height_scale: regia_phys_core::geom::height::Scale::IDENTITY,
        ..GridFrame::default()
    };
    HeightGrid::new(frame, HeightInterp::Bilinear, COLS, COLS, samples).expect("grid")
}

fn run_terrain_slide(mode: Mode) -> u64 {
    let _fp = mode.enter_step();
    let mut rng = Rng::new(0x534c_4944_4531);
    let mut mix = Mix::new_raw(TAG ^ 2);
    let grid = rough_grid(&mut rng);
    let ground = LayeredGround::new(&grid, None, LayeredGroundParams::default());
    let tunings = [
        TerrainWallParams::default(),
        TerrainWallParams {
            slide_rise: 0.3,
            slide_turn: 2.0,
            along_face_loss: 0.1,
            crease_rule: regia_phys_core::motion::CreaseRule::KeepAlong,
            ..TerrainWallParams::default()
        },
    ];
    for params in tunings {
        let mut mover = TerrainWallSlide {
            params,
            ..TerrainWallSlide::default()
        };
        for _ in 0..24 {
            let mut p = Vec3::new(20.0 + rng.f32() * 140.0, 0.0, 20.0 + rng.f32() * 140.0);
            let mut v = Vec3::new(signed(&mut rng, 40.0), 0.0, signed(&mut rng, 40.0));
            for _ in 0..240 {
                let mut body = SlideBody {
                    start: p,
                    position: p + v.scale(DT),
                    velocity: v,
                    rest: None,
                    speed_cap: 60.0,
                };
                let out = mover.slide(&ground, &mut body);
                out.hash_into(&mut mix);
                v = body.velocity;
                p = Vec3::new(body.position.x, out.floor + 1.0, body.position.z);
                mix_vec(&mut mix, p);
                mix_vec(&mut mix, v);
                v.x += signed(&mut rng, 2.0);
                v.z += signed(&mut rng, 2.0);
            }
        }
        mover.hash_into(&mut mix);
    }
    mix.finish()
}

fn push_quad(out: &mut Vec<[[f32; 3]; 3]>, y: f32, x0: f32, x1: f32, z0: f32, z1: f32, up: bool) {
    if up {
        out.push([[x0, y, z0], [x1, y, z1], [x1, y, z0]]);
        out.push([[x0, y, z0], [x0, y, z1], [x1, y, z1]]);
    } else {
        out.push([[x0, y, z0], [x1, y, z0], [x1, y, z1]]);
        out.push([[x0, y, z0], [x1, y, z1], [x0, y, z1]]);
    }
}

fn push_wall(out: &mut Vec<[[f32; 3]; 3]>, a: [f32; 2], b: [f32; 2], y0: f32, y1: f32, lean: f32) {
    out.push([[a[0], y0, a[1]], [b[0], y0, b[1]], [b[0] + lean, y1, b[1]]]);
    out.push([[a[0], y0, a[1]], [b[0] + lean, y1, b[1]], [a[0] + lean, y1, a[1]]]);
}

fn mesh_scene(rng: &mut Rng) -> StaticTriSet {
    let (mut floors, mut solid) = (Vec::new(), Vec::new());
    push_quad(&mut floors, 0.0, -40.0, 40.0, -40.0, 40.0, true);
    for _ in 0..10 {
        let (x, z) = (signed(rng, 30.0), signed(rng, 30.0));
        let (w, h) = (1.0 + rng.f32() * 6.0, 1.0 + rng.f32() * 6.0);
        let (y0, y1) = (1.5 + rng.f32() * 4.0, 0.0);
        let top = y0 + 0.2 + rng.f32() * 2.0;
        push_quad(&mut floors, top, x - w, x + w, z - h, z + h, true);
        push_quad(&mut solid, y0, x - w, x + w, z - h, z + h, false);
        let lean = signed(rng, 0.5);
        push_wall(&mut solid, [x - w, z - h], [x + w, z - h], y1, top, lean);
        push_wall(&mut solid, [x + w, z + h], [x - w, z + h], y1, top, lean);
    }
    for _ in 0..4 {
        let (x, z) = (signed(rng, 30.0), signed(rng, 30.0));
        let y = 2.0 + rng.f32() * 6.0;
        let s = signed(rng, 2.0);
        floors.push([
            [x - 6.0, y + 6.0 * s, z - 6.0],
            [x + 6.0, y - 6.0 * s, z - 6.0],
            [x + 6.0, y - 6.0 * s, z + 6.0],
        ]);
    }
    StaticTriSet::build(&floors, &solid, &[], LayeredGroundParams::default()).expect("scene")
}

fn run_mesh_push(mode: Mode) -> u64 {
    let _fp = mode.enter_step();
    let mut rng = Rng::new(0x4d45_5348_5031);
    let mut mix = Mix::new_raw(TAG ^ 3);
    let mut scratch = Vec::new();
    for _ in 0..6 {
        let set = mesh_scene(&mut rng);
        for _ in 0..40 {
            let mut p = Vec3::new(signed(&mut rng, 35.0), rng.f32() * 3.0, signed(&mut rng, 35.0));
            let mut v = rand_vec(&mut rng, 15.0);
            let r = 0.3 + rng.f32() * 1.2;
            for _ in 0..120 {
                let from = p;
                v.y += signed(&mut rng, 40.0) * DT;
                p += v.scale(DT);
                sweep_roofs(&set, from, &mut p, &mut v, &mut scratch);
                push_out(&set, &mut p, &mut v, r, 0.0, &mut scratch);
                if p.y < 0.0 {
                    p.y = 0.0;
                    v.y = 0.0;
                }
                mix_vec(&mut mix, p);
                mix_vec(&mut mix, v);
            }
        }
    }
    mix.finish()
}

#[test]
fn motion_sweep_golden() {
    let strict = run_sweep(Mode::Strict);
    let fast = run_sweep(Mode::Fast);
    println!("PLATFORM LEGS: motion_sweep_golden 0x{strict:016x}");
    assert_eq!(strict, fast, "Strict and Fast diverged");
    assert_eq!(
        strict, LOCKED_SWEEP,
        "motion_sweep_golden moved: got 0x{strict:016x}"
    );
}

#[test]
fn motion_terrain_slide_golden() {
    let strict = run_terrain_slide(Mode::Strict);
    let fast = run_terrain_slide(Mode::Fast);
    println!("PLATFORM LEGS: motion_terrain_slide_golden 0x{strict:016x}");
    assert_eq!(strict, fast, "Strict and Fast diverged");
    assert_eq!(
        strict, LOCKED_TERRAIN_SLIDE,
        "motion_terrain_slide_golden moved: got 0x{strict:016x}"
    );
}

#[test]
fn motion_mesh_push_golden() {
    let strict = run_mesh_push(Mode::Strict);
    let fast = run_mesh_push(Mode::Fast);
    println!("PLATFORM LEGS: motion_mesh_push_golden 0x{strict:016x}");
    assert_eq!(strict, fast, "Strict and Fast diverged");
    assert_eq!(
        strict, LOCKED_MESH_PUSH,
        "motion_mesh_push_golden moved: got 0x{strict:016x}"
    );
}
