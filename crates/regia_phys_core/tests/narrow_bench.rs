// SPDX-License-Identifier: MPL-2.0
//! Narrowphase cost per pair (ADR-14217): box-box and hull-hull manifold updates on resting and
//! tilted poses. Run in release and read the printed lines; nothing is asserted on time:
//!
//! `cargo test --release -p regia_phys_core --test narrow_bench -- --ignored --nocapture`

use std::hint::black_box;
use std::time::Instant;

use regia_phys_core::contact::sim::{ContactBody, ContactShape, ContactSim};
use regia_phys_core::narrow::hull::Hull;
use regia_phys_core::narrow::vec_math::{Quaternion, Transform, Vec3, abs_f, cross, dot, normalize_quat};
use regia_phys_core::{Material, Shape};

fn body(p: Vec3, q: Quaternion) -> ContactBody {
    ContactBody {
        transform: Transform { p, q },
        center: p,
        local_center: Vec3::ZERO,
        max_extent: Vec3::new(1.0, 1.0, 1.0),
        is_static: false,
        is_fast: false,
    }
}

/// A cuboctahedron (the 12 edge midpoints of a cube: 8 triangle and 6 square faces, 14 in all) as a
/// closed triangle hull wound counter-clockwise from outside.
fn cuboctahedron(s: f32) -> Hull {
    let p = |x: f32, y: f32, z: f32| Vec3::new(x * s, y * s, z * s);
    let points = [
        p(1.0, 1.0, 0.0),
        p(1.0, -1.0, 0.0),
        p(-1.0, 1.0, 0.0),
        p(-1.0, -1.0, 0.0),
        p(1.0, 0.0, 1.0),
        p(1.0, 0.0, -1.0),
        p(-1.0, 0.0, 1.0),
        p(-1.0, 0.0, -1.0),
        p(0.0, 1.0, 1.0),
        p(0.0, 1.0, -1.0),
        p(0.0, -1.0, 1.0),
        p(0.0, -1.0, -1.0),
    ];
    let mut triangles: Vec<[u32; 3]> = Vec::new();
    // Orient every candidate triangle outward and keep those that are hull faces (all points on or
    // behind the plane): brute force over the 220 triples, fine for a fixture.
    let n = points.len() as u32;
    for a in 0..n {
        for b in a + 1..n {
            for c in b + 1..n {
                let (pa, pb, pc) = (points[a as usize], points[b as usize], points[c as usize]);
                let normal = cross(pb - pa, pc - pa);
                if dot(normal, normal) < 1e-12 {
                    continue;
                }
                let d = dot(normal, pa);
                let (mut front, mut back) = (0, 0);
                for q in &points {
                    let side = dot(normal, *q) - d;
                    if side > 1e-6 {
                        front += 1;
                    } else if side < -1e-6 {
                        back += 1;
                    }
                }
                if front > 0 && back > 0 {
                    continue;
                }
                // Square faces have four coplanar points: keep two triangles that do not cross.
                let coplanar: Vec<u32> = (0..n)
                    .filter(|&q| {
                        let side = dot(normal, points[q as usize]) - d;
                        abs_f(side) <= 1e-6
                    })
                    .collect();
                if coplanar.len() == 4 && !is_square_split(&points, &coplanar, [a, b, c]) {
                    continue;
                }
                triangles.push(if front == 0 { [a, b, c] } else { [a, c, b] });
            }
        }
    }
    Hull::from_triangles(&points, &triangles).expect("cuboctahedron is a closed convex hull")
}

/// For a square face, accept only the two triangles that share the diagonal through the face's
/// lowest index.
fn is_square_split(points: &[Vec3], quad: &[u32], tri: [u32; 3]) -> bool {
    let first = quad[0];
    // The corner opposite `first` is the one farthest from it.
    let far = *quad
        .iter()
        .max_by(|&&x, &&y| {
            let dx = points[x as usize] - points[first as usize];
            let dy = points[y as usize] - points[first as usize];
            dot(dx, dx).total_cmp(&dot(dy, dy))
        })
        .expect("four points");
    tri.contains(&first) && tri.contains(&far)
}

#[expect(
    clippy::disallowed_methods,
    reason = "the bench reports wall-clock ns/pair; nothing simulated reads the clock"
)]
fn run(name: &str, a: &Shape, b: &Shape, poses: &[(ContactBody, ContactBody)]) {
    let side = |shape| ContactShape {
        shape,
        material: Material::default(),
        enable_hit_events: false,
    };
    let mut contacts = vec![ContactSim::new(true, false); poses.len()];
    // Warm the caches, then time repeated updates (the steady state of a resting pile).
    for (c, (ba, bb)) in contacts.iter_mut().zip(poses) {
        c.update(side(a), ba, side(b), bb);
    }
    let rounds = 2000;
    let start = Instant::now();
    let mut points = 0usize;
    for _ in 0..rounds {
        for (c, (ba, bb)) in contacts.iter_mut().zip(poses) {
            black_box(c.update(side(a), black_box(ba), side(b), bb));
            points += c.manifold.point_count;
        }
    }
    let ns = start.elapsed().as_nanos() as f64 / (rounds * poses.len()) as f64;
    println!(
        "narrow bench {name}: {ns:.1} ns/pair over {} pairs x {rounds}, {:.2} points/pair",
        poses.len(),
        points as f64 / (rounds * poses.len()) as f64
    );
}

fn poses(gap: f32) -> Vec<(ContactBody, ContactBody)> {
    let mut out = Vec::new();
    let mut seed = 0x2545_f491u32;
    let mut r = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        (seed >> 8) as f32 / 16_777_216.0 - 0.5
    };
    for i in 0..256 {
        let tilt = if i % 2 == 0 { 0.0 } else { 0.3 };
        let qb = normalize_quat(Quaternion::new(
            Vec3::new(tilt * r(), tilt * r(), tilt * r()),
            1.0,
        ));
        let a = body(Vec3::ZERO, Quaternion::IDENTITY);
        let b = body(Vec3::new(0.2 * r(), gap, 0.2 * r()), qb);
        out.push((a, b));
    }
    out
}

#[test]
#[ignore = "bench: run in release with --ignored --nocapture"]
fn narrow_bench() {
    let cube = Shape::Hull(Hull::make_cube(0.5));
    run("box-box", &cube, &cube, &poses(0.99));
    let hull = Shape::Hull(cuboctahedron(0.5));
    run("hull-hull (cuboctahedron, 14 faces)", &hull, &hull, &poses(0.99));
}
