// SPDX-License-Identifier: MPL-2.0
//! Seeded random articulations and states for the articulation tests.
//!
//! The test binary that includes this file also includes `support/rng.rs` as `rng`.

#![allow(dead_code)]

use regia_phys_core::articulation::{Articulation, JointKind, LinkDef, LinkJoint};
use regia_phys_core::linalg::{Mat3, Transform};
use regia_phys_core::{DetMath, Quaternion, Vec3};

use super::rng::Rng;

/// Uniform in `[-scale, scale)`.
pub fn signed(rng: &mut Rng, scale: f32) -> f32 {
    (rng.f32() * 2.0 - 1.0) * scale
}

/// A vector with each component uniform in `[-scale, scale)`.
pub fn vector(rng: &mut Rng, scale: f32) -> Vec3 {
    Vec3::new(signed(rng, scale), signed(rng, scale), signed(rng, scale))
}

/// A random rotation.
pub fn rotation(rng: &mut Rng) -> Quaternion {
    loop {
        let v = vector(rng, 1.0);
        let s = signed(rng, 1.0);
        let q = Quaternion::new(v, s);
        if q.dot(q) > 0.05 {
            return q.normalize();
        }
    }
}

/// A random frame within `reach` of the origin.
pub fn frame(rng: &mut Rng, reach: f32) -> Transform {
    Transform::new(vector(rng, reach), rotation(rng))
}

/// A symmetric positive-definite inertia tensor for a body of `mass`, on random principal axes.
pub fn inertia(rng: &mut Rng, mass: f32) -> Mat3 {
    let principal = Mat3::diagonal(
        mass * (0.02 + 0.3 * rng.f32()),
        mass * (0.02 + 0.3 * rng.f32()),
        mass * (0.02 + 0.3 * rng.f32()),
    );
    principal.rotate_tensor(rotation(rng).to_matrix())
}

fn child_kind(rng: &mut Rng) -> JointKind {
    match rng.range(0u32..10) {
        0 => JointKind::Fixed,
        1..=4 => JointKind::Revolute,
        5 | 6 => JointKind::Prismatic,
        _ => JointKind::Spherical,
    }
}

fn root_kind(rng: &mut Rng) -> JointKind {
    match rng.range(0u32..6) {
        0 => JointKind::Fixed,
        1 => JointKind::Revolute,
        2 => JointKind::Prismatic,
        3 => JointKind::Spherical,
        _ => JointKind::Free,
    }
}

/// A random tree of 1 to `max_links` links: random shape, joint kinds, frames, masses, centers of
/// mass and inertia tensors, with armature on some axes. Keys are distinct and unrelated to the
/// order of the returned links, and a parent may come after its child in the list.
pub fn random_tree(rng: &mut Rng, max_links: usize) -> Vec<LinkDef> {
    let count = rng.range(1usize..max_links + 1);
    // Distinct keys in a shuffled order.
    let mut keys: Vec<u32> = (0..count as u32).map(|i| 3 + 11 * i).collect();
    for i in (1..count).rev() {
        let j = rng.range(0usize..i + 1);
        keys.swap(i, j);
    }
    let mut defs = Vec::with_capacity(count);
    for i in 0..count {
        let parent = if i == 0 {
            None
        } else {
            Some(keys[rng.range(0usize..i)])
        };
        let kind = if i == 0 { root_kind(rng) } else { child_kind(rng) };
        let mut joint = LinkJoint::new(kind, frame(rng, 0.5), frame(rng, 0.3));
        for axis in joint.axes.iter_mut().take(kind.dof_count()) {
            if rng.chance(0.4) {
                axis.armature = 0.2 * rng.f32();
            }
        }
        let mass = 0.2 + 2.8 * rng.f32();
        defs.push(LinkDef {
            key: keys[i],
            parent,
            joint,
            mass,
            center_of_mass: vector(rng, 0.3),
            inertia: inertia(rng, mass),
        });
    }
    // Shuffle the list so parents are not always ahead of their children.
    for i in (1..count).rev() {
        let j = rng.range(0usize..i + 1);
        defs.swap(i, j);
    }
    defs
}

fn write_rotation(out: &mut [f32], q: Quaternion) {
    out.copy_from_slice(&[q.v.x, q.v.y, q.v.z, q.s]);
}

/// Sets a random pose and random generalized velocities of up to `speed` on `articulation`.
pub fn randomize_state(rng: &mut Rng, articulation: &mut Articulation, speed: f32, math: &dyn DetMath) {
    let mut q = articulation.positions().to_vec();
    for link in 0..articulation.link_count() {
        let coords = &mut q[articulation.coordinate_range(link)];
        match articulation.link_def(link).joint.kind {
            JointKind::Fixed => {}
            JointKind::Revolute => coords[0] = signed(rng, 2.5),
            JointKind::Prismatic => coords[0] = signed(rng, 0.6),
            JointKind::Spherical => write_rotation(coords, rotation(rng)),
            JointKind::Free => {
                let p = vector(rng, 1.0);
                coords[..3].copy_from_slice(&p.to_array());
                write_rotation(&mut coords[3..], rotation(rng));
            }
        }
    }
    articulation.set_positions(&q, math).unwrap();
    let v: Vec<f32> = (0..articulation.dof_count())
        .map(|_| signed(rng, speed))
        .collect();
    articulation.set_velocities(&v).unwrap();
}
