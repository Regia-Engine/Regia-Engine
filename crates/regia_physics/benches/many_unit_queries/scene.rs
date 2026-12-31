// SPDX-License-Identifier: MPL-2.0
//! The crowd, the terrain and the props of the `many_unit_queries` bench, and its single calls.

use std::ops::ControlFlow;
use std::time::Duration;

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::Entity;
use regia_phys_core::broadphase::{BroadBody, BroadphaseConfig};
use regia_phys_core::spatial::{DetSpatial, SpatialRow};
use regia_physics::{
    Collider, ColliderShape, PhysicsPlugin, PhysicsWorld, RigidBody, ShapeAxis, WorldQueries,
};
use regia_scene::Transform;

/// Reach of the nearest-enemy query, meters.
pub const SIGHT: f32 = 120.0;
/// Reach of the cone query, meters.
pub const CONE_REACH: f32 = 80.0;
/// Cosine of the cone's half angle (30 degrees).
pub const CONE_COS: f32 = 0.866_025_4;
/// Height of the muzzle above a unit's feet, meters.
const MUZZLE: f32 = 1.4;
const UNIT_RADIUS: f32 = 0.4;

/// What one tick's queries found.
#[derive(Default)]
pub struct Answers {
    pub nearest: Vec<Option<usize>>,
    pub cone: Vec<usize>,
    /// The end of each unit's run in `cone`.
    pub cone_ends: Vec<usize>,
    pub fire: Vec<Option<(Entity, f32)>>,
}

impl Answers {
    /// FNV-1a over every answer in unit order.
    pub fn fingerprint(&self) -> u64 {
        let mut hash = 0xcbf2_9ce4_8422_2325_u64;
        let mut word = |value: u64| hash = (hash ^ value).wrapping_mul(0x0000_0100_0000_01b3);
        for slot in &self.nearest {
            word(slot.map_or(u64::MAX, |s| s as u64));
        }
        for &slot in self.cone.iter().chain(&self.cone_ends) {
            word(slot as u64);
        }
        for hit in &self.fire {
            match hit {
                Some((entity, distance)) => {
                    word(u64::from(entity.index().index()));
                    word(u64::from(distance.to_bits()));
                }
                None => word(u64::MAX),
            }
        }
        hash
    }

    /// The first unit whose answers differ from `other`'s, described.
    pub fn first_difference(&self, other: &Self) -> Option<String> {
        let units = self.nearest.len().max(other.nearest.len());
        let cone = |answers: &Self, unit: usize| -> Option<Vec<usize>> {
            let start = unit
                .checked_sub(1)
                .map_or(Some(0), |before| answers.cone_ends.get(before).copied())?;
            let end = *answers.cone_ends.get(unit)?;
            answers.cone.get(start..end).map(<[usize]>::to_vec)
        };
        let bits = |hit: Option<&Option<(Entity, f32)>>| hit.map(|hit| hit.map(|(e, d)| (e, d.to_bits())));
        (0..units).find_map(|unit| {
            if self.nearest.get(unit) != other.nearest.get(unit) {
                Some(format!(
                    "unit {unit} nearest {:?} != {:?}",
                    self.nearest.get(unit),
                    other.nearest.get(unit)
                ))
            } else if cone(self, unit) != cone(other, unit) {
                Some(format!(
                    "unit {unit} cone {:?} != {:?}",
                    cone(self, unit),
                    cone(other, unit)
                ))
            } else if bits(self.fire.get(unit)) != bits(other.fire.get(unit)) {
                Some(format!(
                    "unit {unit} fire {:?} != {:?}",
                    self.fire.get(unit),
                    other.fire.get(unit)
                ))
            } else {
                None
            }
        })
    }
}

fn unit_value(n: usize, salt: u32) -> f32 {
    let mixed = (n as u32 ^ salt.wrapping_mul(0x9E37_79B9)).wrapping_mul(0x85EB_CA6B);
    ((mixed ^ (mixed >> 13)).wrapping_mul(0xC2B2_AE35) >> 16) as f32 / 65_536.0
}

/// Two teams of units on rolling ground with props.
pub struct Scene {
    app: App,
    entities: Vec<Entity>,
    home: Vec<Vec3>,
    pub index: DetSpatial,
    bodies: Vec<BroadBody>,
    facing: Vec<[f32; 2]>,
}

impl Scene {
    pub fn new(units: usize) -> Self {
        let side = (units as f32 * 900.0).sqrt();
        let mut app = App::new();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
            1.0 / 60.0,
        )));
        let mut fixed = FixedTime::default();
        fixed.hz = 60.0;
        app.insert_resource(fixed).add_plugins(PhysicsPlugin);
        let world = app.world_mut();

        let samples = 129;
        world.spawn((
            Transform::default(),
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::HeightField {
                    nx: samples,
                    nz: samples,
                    heights: (0..samples * samples).map(|i| unit_value(i, 77)).collect(),
                    scale: Vec3::new(side * 1.1, 0.8, side * 1.1),
                },
                ..Collider::default()
            },
        ));
        let place = |n: usize, salt: u32, y: f32| {
            Vec3::new(
                (unit_value(n, salt) - 0.5) * side,
                y,
                (unit_value(n, salt + 1) - 0.5) * side,
            )
        };
        for n in 0..units * 3 {
            let size = 0.5 + unit_value(n, 12) * 1.5;
            world.spawn((
                Transform {
                    translation: place(n, 10, size),
                    rotation: Quat::from_rotation_y(unit_value(n, 13) * 6.0),
                    ..Transform::default()
                },
                RigidBody::static_body(),
                Collider {
                    shape: if n.is_multiple_of(3) {
                        ColliderShape::Cylinder {
                            half_height: size,
                            radius: size * 0.4,
                            axis: ShapeAxis::Y,
                        }
                    } else {
                        ColliderShape::Box {
                            half_extents: Vec3::new(size, size, size * 0.6),
                        }
                    },
                    ..Collider::default()
                },
            ));
        }
        let home: Vec<Vec3> = (0..units).map(|n| place(n, 20, 0.8)).collect();
        let entities = home
            .iter()
            .map(|&at| {
                world
                    .spawn((
                        Transform::from_translation(at + Vec3::Y * 0.9),
                        RigidBody::kinematic(),
                        Collider {
                            shape: ColliderShape::Capsule {
                                half_height: 0.5,
                                radius: UNIT_RADIUS,
                                axis: ShapeAxis::Y,
                            },
                            ..Collider::default()
                        },
                    ))
                    .id()
            })
            .collect();
        let mut scene = Self {
            app,
            entities,
            home,
            index: DetSpatial::new(BroadphaseConfig::default()),
            bodies: Vec::new(),
            facing: (0..units)
                .map(|n| {
                    let angle = unit_value(n, 30) * std::f32::consts::TAU;
                    [angle.cos(), angle.sin()]
                })
                .collect(),
        };
        scene.step(0);
        scene
    }

    /// Moves every unit on a small circle, steps the physics world and builds the spatial index.
    pub fn step(&mut self, tick: usize) {
        let angle = tick as f32 * 0.05;
        self.bodies.clear();
        for (n, &home) in self.home.iter().enumerate() {
            let phase = angle + n as f32;
            let feet = home + Vec3::new(phase.cos(), 0.0, phase.sin()) * 3.0;
            if let Some(mut pose) = self.app.world_mut().get_mut::<Transform>(self.entities[n]) {
                pose.translation = feet + Vec3::Y * 0.9;
            }
            self.bodies.push(BroadBody::new(
                feet.to_array(),
                UNIT_RADIUS,
                [feet.y, feet.y + 1.8],
            ));
        }
        self.app.update();
        let rows: Vec<SpatialRow> = self
            .bodies
            .iter()
            .enumerate()
            .map(|(slot, &body)| SpatialRow {
                slot,
                body,
                group_mask: 1 << (slot % 2),
                flags: 0,
            })
            .collect();
        self.index.build(&rows).expect("slots are 0..n");
    }

    pub fn units(&self) -> usize {
        self.entities.len()
    }

    pub fn entity(&self, unit: usize) -> Entity {
        self.entities[unit]
    }

    pub fn body(&self, unit: usize) -> BroadBody {
        self.bodies[unit]
    }

    pub fn facing(&self, unit: usize) -> [f32; 2] {
        self.facing[unit]
    }

    /// The index mask of the units that are not on this one's team.
    pub fn enemies(&self, unit: usize) -> u64 {
        1 << ((unit + 1) % 2)
    }

    pub fn queries(&self) -> WorldQueries<'_> {
        WorldQueries {
            world: self.app.world().resource::<PhysicsWorld>(),
            layers: None,
        }
    }

    /// The muzzle of `unit` and the point 80 m ahead of it.
    pub fn lane(&self, unit: usize) -> (Vec3, Vec3) {
        let muzzle = Vec3::from_array(self.bodies[unit].pos) + Vec3::Y * MUZZLE;
        let [x, z] = self.facing[unit];
        (muzzle, muzzle + Vec3::new(x, 0.0, z) * CONE_REACH)
    }

    /// The line from `unit` to the chest of `target`, or straight ahead without one.
    pub fn fire_line(&self, unit: usize, target: Option<usize>) -> (Vec3, Vec3) {
        let (muzzle, ahead) = self.lane(unit);
        match target {
            Some(target) => (muzzle, Vec3::from_array(self.bodies[target].pos) + Vec3::Y),
            None => (muzzle, ahead),
        }
    }

    pub fn nearest_enemy(&mut self, unit: usize) -> Option<usize> {
        let at = self.bodies[unit];
        let bodies = &self.bodies;
        let enemies = 1 << ((unit + 1) % 2);
        self.index
            .nearest(at, enemies, SIGHT, |slot| distance_sq(&at, &bodies[slot]))
    }

    /// Appends the enemies in the unit's cone to `out`.
    pub fn enemies_in_cone(&mut self, unit: usize, out: &mut Vec<usize>) {
        let at = self.bodies[unit];
        let dir = self.facing[unit];
        let bodies = &self.bodies;
        let enemies = 1 << ((unit + 1) % 2);
        let _ = self
            .index
            .within_sector(at, dir, CONE_COS, CONE_REACH, enemies, |slot| {
                let body = &bodies[slot];
                let d = distance_sq(&at, body);
                let reach = CONE_REACH + body.radius;
                let (dx, dz) = (body.pos[0] - at.pos[0], body.pos[2] - at.pos[2]);
                let len = (dir[0] * dir[0] + dir[1] * dir[1]).sqrt();
                if d <= reach * reach
                    && (d == 0.0 || dx * dir[0] + dz * dir[1] >= CONE_COS * (d.sqrt() * len))
                {
                    out.push(slot);
                }
                ControlFlow::Continue(())
            });
    }
}

fn distance_sq(a: &BroadBody, b: &BroadBody) -> f32 {
    let (dx, dz) = (b.pos[0] - a.pos[0], b.pos[2] - a.pos[2]);
    dx * dx + dz * dz
}
