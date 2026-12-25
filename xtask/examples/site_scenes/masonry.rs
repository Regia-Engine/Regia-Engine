// SPDX-License-Identifier: MPL-2.0
//! The physics still: a dry-laid stone wall and the boulder that goes through it, stepped by the
//! engine's deterministic physics world and frozen at one fixed tick.

use rapier3d::prelude::{ColliderBuilder, RigidBodyBuilder, RigidBodyHandle, RigidBodyType};
use regia_core::glam::{Quat, Vec3};
use regia_physics::PhysicsWorld;
use regia_physics::convert::{from_rapier_rotation, from_rapier_vec3, to_rapier_rotation, to_rapier_vec3};
use regia_physics::destruction::{add_fixed_box, step_standalone};

use super::land::{PAD, PAD_Y, fbm};
use super::rocks::{Dice, Mesh, Shape, boulder, stone_block};

/// Fixed step of the simulation, seconds.
const STEP: f32 = 1.0 / 60.0;
/// Stone density, kg/m³.
const STONE: f32 = 2500.0;
/// Wall length along its own axis, metres.
const LENGTH: f32 = 8.4;
/// Courses in the wall.
const COURSES: u32 = 13;
/// Thinnest and thickest course, metres.
const COURSE_M: [f32; 2] = [0.13, 0.26];
/// Wall thickness, metres.
const THICKNESS: f32 = 0.42;
/// Radius of the boulder, metres.
const BOULDER_M: f32 = 0.72;
/// Boulder speed at launch, m/s.
const SPEED: f32 = 13.0;
/// Clear distance the boulder travels before it meets the wall, metres.
const RUN_UP: f32 = 1.3;

/// What the simulation leaves behind for the renderer.
pub struct Frozen {
    /// Wall blocks and their broken pieces, world space.
    pub blocks: Mesh,
    /// The boulder, world space.
    pub boulder: Mesh,
    /// Center of the boulder, metres.
    pub boulder_at: Vec3,
    /// Point where the boulder met the wall, metres.
    pub impact: Vec3,
    /// Bodies simulated.
    pub bodies: usize,
    /// FNV-1a hash of every body's final position and rotation bits.
    pub state_hash: u64,
}

struct Piece {
    handle: RigidBodyHandle,
    mesh: Mesh,
    tint: [f32; 3],
}

struct Layout {
    yaw: Quat,
    base: Vec3,
}

impl Layout {
    fn at(&self, local: Vec3) -> Vec3 {
        self.base + self.yaw * local
    }
}

fn add_block(physics: &mut PhysicsWorld, center: Vec3, rotation: Quat, half: Vec3) -> RigidBodyHandle {
    let body = physics.bodies.insert(
        RigidBodyBuilder::new(RigidBodyType::Dynamic)
            .translation(to_rapier_vec3(center))
            .build(),
    );
    if let Some(body) = physics.bodies.get_mut(body) {
        body.set_rotation(to_rapier_rotation(rotation), true);
    }
    let collider = ColliderBuilder::cuboid(half.x, half.y, half.z)
        .density(STONE)
        .friction(0.7)
        .restitution(0.05)
        .build();
    let PhysicsWorld {
        bodies, colliders, ..
    } = physics;
    colliders.insert_with_parent(collider, body, bodies);
    body
}

fn stone_tint(dice: &mut Dice) -> [f32; 3] {
    let tone = dice.range(0.72, 1.12);
    let warm = dice.range(-0.05, 0.07);
    [tone * (1.0 + warm), tone, tone * (1.0 - warm * 1.4)]
}

/// Splits a block into a small grid of broken pieces that fill the same space.
fn shatter(half: Vec3, dice: &mut Dice) -> Vec<(Vec3, Vec3)> {
    let along = if half.x > 0.16 { 3 } else { 2 };
    let mut cuts = vec![-half.x];
    for i in 1..along {
        let even = -half.x + 2.0 * half.x * i as f32 / along as f32;
        cuts.push(even + dice.range(-0.25, 0.25) * half.x / along as f32);
    }
    cuts.push(half.x);
    let mut pieces = Vec::new();
    for pair in cuts.windows(2) {
        let split = dice.range(-0.35, 0.35) * half.z;
        for (z0, z1) in [(-half.z, split), (split, half.z)] {
            pieces.push((
                Vec3::new((pair[0] + pair[1]) * 0.5, 0.0, (z0 + z1) * 0.5),
                Vec3::new((pair[1] - pair[0]) * 0.5, half.y, (z1 - z0) * 0.5),
            ));
        }
    }
    pieces
}

/// Top of the ruined wall at `x` along it, as a share of the full height.
fn skyline(x: f32) -> f32 {
    let t = (x / (LENGTH * 0.5)).abs();
    let step = if x > 0.0 { 0.62 } else { 0.38 };
    let ragged = 0.10 * fbm(x, 3.0, 1.7, 2, 17);
    (0.97 - step * ((t - 0.45) / 0.55).clamp(0.0, 1.0) + ragged).clamp(0.0, 1.0)
}

/// Bottom and height of every course, metres: thick courses low down, thin ones above.
fn courses() -> Vec<[f32; 2]> {
    let mut dice = Dice::new(611);
    let mut bottom = 0.0;
    (0..COURSES)
        .map(|course| {
            let low = 1.0 - course as f32 / COURSES as f32;
            let share = (0.55 * low + 0.65 * dice.roll()).min(1.0);
            let height = COURSE_M[0] + (COURSE_M[1] - COURSE_M[0]) * share;
            let row = [bottom, height];
            bottom += height;
            row
        })
        .collect()
}

fn build_wall(physics: &mut PhysicsWorld, layout: &Layout, hit: Vec3) -> Vec<Piece> {
    let mut dice = Dice::new(4021);
    let mut pieces = Vec::new();
    let gap = 0.0015;
    let rows = courses();
    let full: f32 = rows.iter().map(|row| row[1]).sum();
    for (course, [bottom, height]) in rows.into_iter().enumerate() {
        let y = bottom + height * 0.5;
        let mut x = -LENGTH * 0.5 + if course % 2 == 0 { 0.0 } else { 0.17 };
        while x < LENGTH * 0.5 - 0.15 {
            // Mostly short stones with a long one now and then.
            let width = (0.22 + 0.42 * dice.roll().powf(1.6)).min(LENGTH * 0.5 - x);
            let center = x + width * 0.5;
            x += width;
            if width < 0.15 || y > skyline(center) * full {
                continue;
            }
            // Every fourth stone reaches through the wall; the others are laid as two faces.
            let through = dice.roll() < 0.25;
            let leaves: &[f32] = if through { &[0.0] } else { &[-1.0, 1.0] };
            for leaf in leaves {
                let depth = if through { THICKNESS } else { THICKNESS * 0.5 };
                let half = Vec3::new(width, height, depth) * 0.5 - Vec3::splat(gap);
                let local = Vec3::new(center, y, leaf * THICKNESS * 0.25);
                let tint = stone_tint(&mut dice);
                let near = (local - Vec3::new(hit.x, hit.y, local.z)).length() < BOULDER_M * 0.95;
                let parts = if near {
                    shatter(half, &mut dice)
                } else {
                    vec![(Vec3::ZERO, half)]
                };
                let broken = parts.len() > 1;
                for (offset, part) in parts {
                    let seed = pieces.len() as u32 + 1;
                    let cuts = if broken { 5 } else { (dice.roll() * 3.0) as u32 };
                    let handle = add_block(
                        physics,
                        layout.at(local + offset),
                        layout.yaw,
                        part - Vec3::splat(gap * 0.5),
                    );
                    pieces.push(Piece {
                        handle,
                        mesh: stone_block(part, seed, cuts, 1.3),
                        tint,
                    });
                }
            }
        }
    }
    pieces
}

/// Lays the wall, lets it settle, launches the boulder and stops `ticks` steps later.
/// `yaw_deg` turns the wall about the vertical; the boulder comes through along its −Z.
pub fn simulate(ticks: u32, yaw_deg: f32) -> Frozen {
    let layout = Layout {
        yaw: Quat::from_rotation_y(yaw_deg.to_radians()),
        base: Vec3::new(PAD[0], PAD_Y, PAD[1]),
    };
    let mut physics = PhysicsWorld::default();
    add_fixed_box(
        &mut physics,
        [layout.base.x, PAD_Y - 1.0, layout.base.z],
        [40.0, 1.0, 40.0],
    );
    let hit = Vec3::new(0.25, 1.25, 0.0);
    let pieces = build_wall(&mut physics, &layout, hit);
    let gravity = [0.0, -9.81, 0.0];
    for _ in 0..45 {
        step_standalone(&mut physics, STEP, gravity);
    }
    let start = layout.at(Vec3::new(
        hit.x,
        hit.y + 0.12,
        -(RUN_UP + BOULDER_M + THICKNESS * 0.5),
    ));
    let velocity = layout.yaw * Vec3::new(0.0, -0.4, SPEED);
    let rolling = physics.bodies.insert(
        RigidBodyBuilder::new(RigidBodyType::Dynamic)
            .translation(to_rapier_vec3(start))
            .linvel(to_rapier_vec3(velocity))
            .angvel(to_rapier_vec3(layout.yaw * Vec3::new(5.0, 0.6, 0.0)))
            .build(),
    );
    {
        let PhysicsWorld {
            bodies, colliders, ..
        } = &mut physics;
        let shape = ColliderBuilder::ball(BOULDER_M * 0.95)
            .density(2700.0)
            .friction(0.6)
            .build();
        colliders.insert_with_parent(shape, rolling, bodies);
    }
    for _ in 0..ticks {
        step_standalone(&mut physics, STEP, gravity);
    }

    let mut state_hash = 0xcbf2_9ce4_8422_2325_u64;
    let mut pose = |handle: RigidBodyHandle| {
        let body = physics.bodies.get(handle)?;
        let (at, turn) = (
            from_rapier_vec3(body.translation()),
            from_rapier_rotation(*body.rotation()),
        );
        for value in at.to_array().into_iter().chain(turn.to_array()) {
            for byte in value.to_bits().to_le_bytes() {
                state_hash = (state_hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        Some((at, turn))
    };
    let mut blocks = Mesh::default();
    for piece in &pieces {
        if let Some((at, turn)) = pose(piece.handle) {
            blocks.append(&piece.mesh, turn, Vec3::ONE, at, piece.tint);
        }
    }
    let shape = Shape {
        subdivisions: 6,
        cuts: 16,
        relief: 0.10,
        uv_scale: 0.9,
    };
    let mut rock = Mesh::default();
    let mut boulder_at = start;
    if let Some((at, turn)) = pose(rolling) {
        rock.append(
            &boulder(71, shape),
            turn,
            Vec3::splat(BOULDER_M),
            at,
            [0.80, 0.77, 0.72],
        );
        boulder_at = at;
    }
    Frozen {
        blocks,
        boulder: rock,
        boulder_at,
        impact: layout.at(hit),
        bodies: pieces.len() + 1,
        state_hash,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wall_stands_until_the_boulder_arrives_and_repeats_bit_for_bit() {
        let before = simulate(2, 0.0);
        let top = before
            .blocks
            .vertices
            .iter()
            .fold(f32::MIN, |top, v| top.max(v.position[1]));
        let full = PAD_Y + courses().iter().map(|row| row[1]).sum::<f32>();
        assert!(
            top < full + 0.01 && top > full - 0.45,
            "wall top {top}, laid to {full}"
        );
        let after = simulate(14, 0.0);
        assert!(after.boulder_at.z > before.boulder_at.z + 1.0);
        assert_eq!(after.state_hash, simulate(14, 0.0).state_hash);
    }
}
