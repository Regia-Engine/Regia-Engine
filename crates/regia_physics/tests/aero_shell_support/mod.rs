// SPDX-License-Identifier: MPL-2.0
//! Shapes and motions shared by the `aero_shell_*` tests. Each test binary uses a part of it.
#![allow(dead_code)]

use regia_core::math::{Quat, Vec3};
use regia_physics::aero::Kinematics;
use regia_physics::aero::shell::{AeroShell, ShellSource};

/// An axis-aligned box: center and full size.
pub type Part = (Vec3, Vec3);

pub fn boxes(parts: &[Part]) -> ShellSource {
    let mut source = ShellSource::new();
    for (center, size) in parts {
        source
            .add_box(*center, *size * 0.5, Quat::IDENTITY)
            .expect("box part");
    }
    source
}

pub fn box_shell(parts: &[Part]) -> AeroShell {
    AeroShell::scan(&boxes(parts)).expect("scan")
}

/// A closed sphere mesh of `2 · slices · (stacks − 1)` triangles.
pub fn sphere(radius: f32, slices: u32, stacks: u32) -> (Vec<Vec3>, Vec<u32>) {
    use std::f32::consts::{PI, TAU};
    let mut positions = vec![Vec3::Y * radius];
    for stack in 1..stacks {
        let (sin, cos) = (PI * stack as f32 / stacks as f32).sin_cos();
        for slice in 0..slices {
            let (z, x) = (TAU * slice as f32 / slices as f32).sin_cos();
            positions.push(Vec3::new(x * sin, cos, z * sin) * radius);
        }
    }
    positions.push(Vec3::NEG_Y * radius);
    let last = positions.len() as u32 - 1;
    let ring = |stack: u32, slice: u32| 1 + (stack - 1) * slices + slice % slices;
    let mut indices = Vec::new();
    for slice in 0..slices {
        indices.extend([0, ring(1, slice + 1), ring(1, slice)]);
        for stack in 1..stacks - 1 {
            let (a, b) = (ring(stack, slice), ring(stack, slice + 1));
            let (c, d) = (ring(stack + 1, slice), ring(stack + 1, slice + 1));
            indices.extend([a, b, d, a, d, c]);
        }
        indices.extend([last, ring(stacks - 1, slice), ring(stacks - 1, slice + 1)]);
    }
    (positions, indices)
}

pub fn sphere_shell(radius: f32, slices: u32, stacks: u32) -> AeroShell {
    let (positions, indices) = sphere(radius, slices, stacks);
    let mut source = ShellSource::new();
    source.add_triangles(&positions, &indices).expect("sphere");
    AeroShell::scan(&source).expect("scan")
}

/// Motion of a body at sea level with its center of mass at the world origin.
pub fn moving(rotation: Quat, linear_velocity: Vec3, angular_velocity: Vec3) -> Kinematics {
    Kinematics {
        center_of_mass: Vec3::ZERO,
        rotation,
        linear_velocity,
        angular_velocity,
    }
}

/// A small aircraft: fuselage along z (nose toward −z), a wing through it, a tailplane and a fin.
pub fn aircraft_parts() -> Vec<Part> {
    vec![
        (Vec3::ZERO, Vec3::new(1.0, 1.0, 7.0)),
        (Vec3::new(0.0, 0.1, -0.5), Vec3::new(10.0, 0.15, 1.4)),
        (Vec3::new(0.0, 0.2, 3.1), Vec3::new(3.4, 0.08, 0.8)),
        (Vec3::new(0.0, 1.0, 3.1), Vec3::new(0.08, 1.4, 0.8)),
    ]
}

/// A slim body along z (nose toward −z) with four fins whose middle is at `fins_z`.
pub fn finned_body(fins_z: f32) -> Vec<Part> {
    vec![
        (Vec3::ZERO, Vec3::new(0.3, 0.3, 4.0)),
        (Vec3::new(0.0, 0.0, fins_z), Vec3::new(1.5, 0.03, 0.4)),
        (Vec3::new(0.0, 0.0, fins_z), Vec3::new(0.03, 1.5, 0.4)),
    ]
}

/// A small seeded generator (SplitMix64) for repeatable random states.
pub struct Random(pub u64);

impl Random {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform in −1..1.
    pub fn signed(&mut self) -> f32 {
        (self.next() >> 40) as f32 / (1_u64 << 23) as f32 - 1.0
    }

    pub fn vector(&mut self) -> Vec3 {
        Vec3::new(self.signed(), self.signed(), self.signed())
    }

    pub fn rotation(&mut self) -> Quat {
        let q = Quat::from_xyzw(self.signed(), self.signed(), self.signed(), self.signed());
        if q.length_squared() > 1e-3 {
            q.normalize()
        } else {
            Quat::IDENTITY
        }
    }
}
