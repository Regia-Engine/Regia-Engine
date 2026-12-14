// SPDX-License-Identifier: MPL-2.0
//! Shared scene builders of the controller seam tests: helpers and the 20-controller, 200-body
//! crowd used by the determinism test and the Strict golden.

#![allow(
    dead_code,
    reason = "each including test binary uses a different subset of the helpers"
)]

use regia_phys_core::arena::EntityId;
use regia_phys_core::det_math::Mode;
use regia_phys_core::geom::shape::{MassData, Shape};
use regia_phys_core::hash::{Mix, STATE_HASH_TAG, StateHash};
use regia_phys_core::linalg::{Quaternion, Vec3};
use regia_phys_core::seam::{ControllerDef, Seam, SeamEvent, SeamParams, StandIn, collider_to_shape};
use regia_phys_core::types::ColliderShape;
use regia_phys_core::world::{BodyId, WorldDef};
use regia_phys_core::{BodyDef, BodyType, ShapeDef};

use super::rng::Rng;

pub const DT: f32 = 1.0 / 60.0;

pub fn eid(index: u32) -> EntityId {
    EntityId { index, generation: 0 }
}

pub fn world_def() -> WorldDef {
    WorldDef {
        gravity: Vec3::ZERO,
        enable_sleep: false,
        ..WorldDef::default()
    }
}

pub fn boxed(hx: f32, hy: f32, hz: f32) -> ColliderShape {
    ColliderShape::Box {
        centre: [0.0; 3],
        half: [hx, hy, hz],
    }
}

pub fn controller(
    entity: u32,
    position: Vec3,
    velocity: Vec3,
    shape: ColliderShape,
    mass: f32,
) -> ControllerDef {
    ControllerDef {
        entity: eid(entity),
        position,
        rotation: Quaternion::IDENTITY,
        velocity,
        shape,
        mass,
        stand_in: StandIn::Kinematic,
    }
}

/// Add a body of `body_type` with `shape` at `position`; a dynamic body gets exactly `mass`.
pub fn add_body(
    seam: &mut Seam,
    entity: u32,
    body_type: BodyType,
    position: Vec3,
    velocity: Vec3,
    shape: ColliderShape,
    mass: f32,
) -> BodyId {
    let mut sdef = ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.1));
    sdef.material.friction = 0.0;
    let mut def = BodyDef::new(body_type, position, sdef);
    def.linear_velocity = velocity;
    def.enable_sleep = false;
    let id = seam.create_body(eid(entity), &def, shape).expect("body");
    if body_type == BodyType::Dynamic {
        set_mass(seam, id, shape, mass);
    }
    id
}

pub fn set_mass(seam: &mut Seam, id: BodyId, shape: ColliderShape, mass: f32) {
    let unit = collider_to_shape(shape).expect("shape").mass_data(1.0);
    let k = mass / unit.mass;
    seam.world_mut().set_mass_data(
        id,
        MassData {
            mass,
            center: unit.center,
            inertia: unit.inertia.scale(k),
        },
    );
}

/// 20 controllers and 200 bodies (half Push, half Obstacle by mass) in a crossing field.
pub fn crowd(mode: Mode) -> Seam {
    let mut seam = Seam::new(WorldDef { mode, ..world_def() }, SeamParams::default());
    let mut rng = Rng::new(0x5ea3);
    for i in 0..20u32 {
        let lane = i as f32 * 1.6 - 15.0;
        let shape = if i.is_multiple_of(2) {
            boxed(0.6, 0.5, 0.6)
        } else {
            ColliderShape::Sphere { radius: 0.6 }
        };
        let v = Vec3::new(4.0 + rng.f32() * 4.0, 0.0, (rng.f32() - 0.5) * 1.0);
        seam.add_controller(&controller(1 + i, Vec3::new(-14.0, 0.0, lane), v, shape, 400.0))
            .expect("controller");
    }
    for i in 0..200u32 {
        let (gx, gz) = ((i % 10) as f32, (i / 10) as f32);
        let p = Vec3::new(-6.0 + gx * 1.5, 0.0, -15.0 + gz * 1.55);
        let mass = if i.is_multiple_of(2) {
            20.0 + rng.f32() * 300.0
        } else {
            400.0 + rng.f32() * 3000.0
        };
        let shape = if i.is_multiple_of(3) {
            ColliderShape::Sphere { radius: 0.3 }
        } else {
            boxed(0.3, 0.3, 0.3)
        };
        add_body(&mut seam, 100 + i, BodyType::Dynamic, p, Vec3::ZERO, shape, mass);
    }
    seam
}

/// Hash of one tick's events (kinds, ids and the bits of every number).
pub fn event_digest(events: &[SeamEvent]) -> u64 {
    let mut mix = Mix::new(STATE_HASH_TAG);
    for e in events {
        mix.u64(e.kind as u64);
        mix.u64(u64::from(e.a.index));
        mix.u64(u64::from(e.b.index));
        for v in [e.impulse, e.point, e.normal, e.friction_impulse] {
            v.hash_into(&mut mix);
        }
        mix.f32(e.normal_impulse);
        mix.f32(e.closing_speed);
    }
    mix.finish()
}
