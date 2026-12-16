// SPDX-License-Identifier: MPL-2.0
//! Differential seat-helper tests on a fixed-seed PCG32 stream.

#[path = "support/rng.rs"]
mod rng;
use regia_phys_core::PinnedLibm;
use regia_phys_core::character::seat;
use regia_phys_core::linalg::Vec3;
use regia_phys_core::types::{Basis3, BasisPose};
use rng::Rng;

mod source {
    use super::*;
    use regia_phys_core::types::{Basis3 as Mat3, BasisPose as Transform};

    fn add(a: Vec3, b: Vec3) -> Vec3 {
        a + b
    }
    fn scale(a: Vec3, k: f32) -> Vec3 {
        Vec3::new(a.x * k, a.y * k, a.z * k)
    }
    #[expect(
        clippy::disallowed_methods,
        reason = "The test-only oracle preserves the scalar square root; runtime uses DetMath (ADR-15415)."
    )]
    fn normalize_or(v: Vec3, fallback: Vec3) -> Vec3 {
        let len2 = v.x * v.x + v.y * v.y + v.z * v.z;
        if len2.is_finite() && len2 > 1e-12 {
            let inv = 1.0 / len2.sqrt();
            Vec3::new(v.x * inv, v.y * inv, v.z * inv)
        } else {
            fallback
        }
    }

    pub fn carry_to_model(nodes: &[(String, String, [f32; 12])], parent: &str, p: [f32; 3]) -> [f32; 3] {
        let mut p = p;
        let mut cur = parent.to_owned();
        for _ in 0..nodes.len() {
            let Some((_, up, m)) = nodes.iter().find(|(n, _, _)| n.eq_ignore_ascii_case(&cur)) else {
                break;
            };
            p = [
                m[0] * p[0] + m[3] * p[1] + m[6] * p[2] + m[9],
                m[1] * p[0] + m[4] * p[1] + m[7] * p[2] + m[10],
                m[2] * p[0] + m[5] * p[1] + m[8] * p[2] + m[11],
            ];
            cur = up.clone();
        }
        p
    }
    pub fn seat_point(transform: &Transform, offset: Vec3) -> Vec3 {
        if offset == Vec3::ZERO {
            return transform.position;
        }
        let r = &transform.rotation;
        add(
            transform.position,
            add(
                add(scale(r.right, offset.x), scale(r.up, offset.y)),
                scale(r.front, offset.z),
            ),
        )
    }
    pub fn upright(front: Vec3) -> Mat3 {
        let f = normalize_or(Vec3::new(front.x, 0.0, front.z), Vec3::new(0.0, 0.0, 1.0));
        Mat3 {
            right: Vec3::new(f.z, 0.0, -f.x),
            up: Vec3::new(0.0, 1.0, 0.0),
            front: f,
        }
    }
}
fn draw(rng: &mut Rng) -> f32 {
    (rng.f32() * 2.0 - 1.0) * 4.0
}
fn vec(rng: &mut Rng) -> Vec3 {
    Vec3::new(draw(rng), draw(rng), draw(rng))
}
fn bits(v: Vec3) -> [u32; 3] {
    v.to_array().map(f32::to_bits)
}
fn basis_bits(b: Basis3) -> [[u32; 3]; 3] {
    [bits(b.right), bits(b.up), bits(b.front)]
}

#[test]
fn carry_to_model_matches_verbatim_on_seeded_chains_cycles_and_missing_parents() {
    let mut rng = Rng::new(0x4341_5252_5953);
    for case in 0usize..10_000 {
        let count = (rng.next_u32() % 7) as usize;
        let mut nodes = Vec::new();
        for i in 0..count {
            let m = core::array::from_fn(|_| draw(&mut rng));
            let parent = if case.is_multiple_of(3) {
                format!("NODE{}", (i + 1) % count)
            } else {
                format!("NODE{}", i + 1)
            };
            nodes.push((format!("node{i}"), parent, m));
        }
        let p = vec(&mut rng).to_array();
        let parent = if case.is_multiple_of(5) { "absent" } else { "NODE0" };
        assert_eq!(
            seat::carry_to_model(&nodes, parent, p).map(f32::to_bits),
            source::carry_to_model(&nodes, parent, p).map(f32::to_bits)
        );
    }
}
#[test]
fn seat_point_matches_verbatim_on_seeded_basis_poses() {
    let mut rng = Rng::new(0x5345_4154_5054);
    for case in 0usize..10_000 {
        let pose = BasisPose {
            position: vec(&mut rng),
            rotation: Basis3 {
                right: vec(&mut rng),
                up: vec(&mut rng),
                front: vec(&mut rng),
            },
        };
        let offset = if case.is_multiple_of(10) {
            Vec3::ZERO
        } else {
            vec(&mut rng)
        };
        assert_eq!(
            bits(seat::seat_point(&pose, offset)),
            bits(source::seat_point(&pose, offset))
        );
    }
    let p = BasisPose::at(Vec3::new(-0.0, 0.0, -0.0));
    assert_eq!(bits(seat::seat_point(&p, Vec3::ZERO)), bits(p.position));
}
#[test]
fn upright_matches_verbatim_on_seeded_directions() {
    let mut rng = Rng::new(0x5550_5249_4748);
    for case in 0usize..10_000 {
        let front = if case.is_multiple_of(10) {
            Vec3::new(0.0, draw(&mut rng), -0.0)
        } else {
            vec(&mut rng)
        };
        assert_eq!(
            basis_bits(seat::upright(&PinnedLibm, front)),
            basis_bits(source::upright(front))
        );
    }
}
