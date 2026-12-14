// SPDX-License-Identifier: MPL-2.0
//! Snapshot ([`DetState`]) and hash ([`StateHash`]) of a [`Seam`]: parameters, controllers (with
//! their stand-in links and pending reactions), seam bodies, touch streaks and the solver world.
//! The pair-kind table, the pre-solve veto, the event list and the pipeline scratch are derived at
//! the start of every step and are neither saved nor hashed.

use std::collections::BTreeMap;

use super::{Controller, Seam, SeamBody, SeamParams, StandIn};
use crate::arena::EntityId;
use crate::collide::StepParams;
use crate::hash::{Mix, StateHash};
use crate::joint::JointId;
use crate::linalg::{Quaternion, Vec3};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};
use crate::types::ColliderShape;
use crate::world::{BodyId, World};

fn save_entity(e: EntityId, w: &mut DetWriter) {
    w.u32(e.index);
    w.u32(e.generation);
}

fn load_entity(r: &mut DetReader<'_>) -> Result<EntityId, DetStateError> {
    Ok(EntityId {
        index: r.u32()?,
        generation: r.u32()?,
    })
}

fn hash_entity(e: EntityId, mix: &mut Mix) {
    mix.u64(u64::from(e.index));
    mix.u64(u64::from(e.generation));
}

fn hash_body(id: BodyId, mix: &mut Mix) {
    mix.u64(i64::from(id.raw()) as u64);
}

fn save_shape(s: ColliderShape, w: &mut DetWriter) {
    match s {
        ColliderShape::None => w.u8(0),
        ColliderShape::Sphere { radius } => {
            w.u8(1);
            w.f32(radius);
        }
        ColliderShape::Box { centre, half } => {
            w.u8(2);
            for v in centre.into_iter().chain(half) {
                w.f32(v);
            }
        }
        ColliderShape::Hull { centre, radius, wall } => {
            w.u8(3);
            for v in centre.into_iter().chain([radius, wall]) {
                w.f32(v);
            }
        }
    }
}

fn load_shape(r: &mut DetReader<'_>) -> Result<ColliderShape, DetStateError> {
    match r.u8()? {
        0 => Ok(ColliderShape::None),
        1 => Ok(ColliderShape::Sphere { radius: r.f32()? }),
        2 => Ok(ColliderShape::Box {
            centre: [r.f32()?, r.f32()?, r.f32()?],
            half: [r.f32()?, r.f32()?, r.f32()?],
        }),
        3 => Ok(ColliderShape::Hull {
            centre: [r.f32()?, r.f32()?, r.f32()?],
            radius: r.f32()?,
            wall: r.f32()?,
        }),
        _ => Err(DetStateError::bad_value("unknown collider shape tag")),
    }
}

fn hash_shape(s: ColliderShape, mix: &mut Mix) {
    match s {
        ColliderShape::None => mix.u64(0),
        ColliderShape::Sphere { radius } => {
            mix.u64(1);
            mix.f32(radius);
        }
        ColliderShape::Box { centre, half } => {
            mix.u64(2);
            for v in centre.into_iter().chain(half) {
                mix.f32(v);
            }
        }
        ColliderShape::Hull { centre, radius, wall } => {
            mix.u64(3);
            for v in centre.into_iter().chain([radius, wall]) {
                mix.f32(v);
            }
        }
    }
}

fn save_stand_in(s: StandIn, w: &mut DetWriter) {
    match s {
        StandIn::Kinematic => w.u8(0),
        StandIn::Driven {
            hertz,
            damping_ratio,
            max_force,
        } => {
            w.u8(1);
            w.f32(hertz);
            w.f32(damping_ratio);
            w.f32(max_force);
        }
    }
}

fn load_stand_in(r: &mut DetReader<'_>) -> Result<StandIn, DetStateError> {
    match r.u8()? {
        0 => Ok(StandIn::Kinematic),
        1 => Ok(StandIn::Driven {
            hertz: r.f32()?,
            damping_ratio: r.f32()?,
            max_force: r.f32()?,
        }),
        _ => Err(DetStateError::bad_value("unknown stand-in tag")),
    }
}

fn hash_stand_in(s: StandIn, mix: &mut Mix) {
    match s {
        StandIn::Kinematic => mix.u64(0),
        StandIn::Driven {
            hertz,
            damping_ratio,
            max_force,
        } => {
            mix.u64(1);
            mix.f32(hertz);
            mix.f32(damping_ratio);
            mix.f32(max_force);
        }
    }
}

impl DetState for SeamParams {
    const STATE_TAG: [u8; 8] = *b"physeamp";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.f32(self.obstacle_mass_ratio);
        w.f32(self.stand_in_restitution);
        w.f32(self.stand_in_friction);
        w.f32(self.obstacle_restitution);
        w.f32(self.obstacle_friction);
        w.f32(self.event_threshold);
        self.pipeline.save(w);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            obstacle_mass_ratio: r.f32()?,
            stand_in_restitution: r.f32()?,
            stand_in_friction: r.f32()?,
            obstacle_restitution: r.f32()?,
            obstacle_friction: r.f32()?,
            event_threshold: r.f32()?,
            pipeline: StepParams::load(r)?,
        })
    }
}

impl StateHash for SeamParams {
    fn hash_into(&self, mix: &mut Mix) {
        mix.f32(self.obstacle_mass_ratio);
        mix.f32(self.stand_in_restitution);
        mix.f32(self.stand_in_friction);
        mix.f32(self.obstacle_restitution);
        mix.f32(self.obstacle_friction);
        mix.f32(self.event_threshold);
        self.pipeline.hash_into(mix);
    }
}

fn save_controller(c: &Controller, w: &mut DetWriter) {
    save_entity(c.entity, w);
    c.position.save(w);
    c.rotation.save(w);
    c.velocity.save(w);
    save_shape(c.shape, w);
    w.f32(c.mass);
    save_stand_in(c.stand_in, w);
    w.i32(c.stand_in_body.raw());
    match c.anchor {
        None => w.bool(false),
        Some((body, joint)) => {
            w.bool(true);
            w.i32(body.raw());
            w.i32(joint.0);
        }
    }
    c.pending.save(w);
}

fn load_controller(r: &mut DetReader<'_>) -> Result<Controller, DetStateError> {
    Ok(Controller {
        entity: load_entity(r)?,
        position: Vec3::load(r)?,
        rotation: Quaternion::load(r)?,
        velocity: Vec3::load(r)?,
        shape: load_shape(r)?,
        mass: r.f32()?,
        stand_in: load_stand_in(r)?,
        stand_in_body: BodyId::from_raw(r.i32()?),
        anchor: if r.bool()? {
            Some((BodyId::from_raw(r.i32()?), JointId(r.i32()?)))
        } else {
            None
        },
        pending: Vec3::load(r)?,
    })
}

impl StateHash for Controller {
    fn hash_into(&self, mix: &mut Mix) {
        hash_entity(self.entity, mix);
        self.position.hash_into(mix);
        self.rotation.hash_into(mix);
        self.velocity.hash_into(mix);
        hash_shape(self.shape, mix);
        mix.f32(self.mass);
        hash_stand_in(self.stand_in, mix);
        hash_body(self.stand_in_body, mix);
        match self.anchor {
            None => mix.u64(0),
            Some((body, joint)) => {
                mix.u64(1);
                hash_body(body, mix);
                mix.u64(i64::from(joint.0) as u64);
            }
        }
        self.pending.hash_into(mix);
    }
}

fn sorted_unique<T>(items: &[T], key: impl Fn(&T) -> EntityId) -> bool {
    items.windows(2).all(|w| key(&w[0]) < key(&w[1]))
}

impl DetState for Seam {
    const STATE_TAG: [u8; 8] = *b"physeam\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        let _span = tracing::trace_span!("phys_seam.save").entered();
        self.params.save(w);
        w.seq(&self.controllers, |w, c| save_controller(c, w));
        w.seq(&self.bodies, |w, b| {
            save_entity(b.entity, w);
            w.i32(b.body.raw());
            save_shape(b.shape, w);
        });
        w.length(self.touches.len());
        for (&(c, o), &speed) in &self.touches {
            save_entity(c, w);
            save_entity(o, w);
            w.f32(speed);
        }
        w.state(&self.world);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let params = SeamParams::load(r)?;
        let controllers = r.seq(load_controller)?;
        let bodies = r.seq(|r| {
            Ok(SeamBody {
                entity: load_entity(r)?,
                body: BodyId::from_raw(r.i32()?),
                shape: load_shape(r)?,
            })
        })?;
        if !sorted_unique(&controllers, |c| c.entity) || !sorted_unique(&bodies, |b| b.entity) {
            return Err(DetStateError::bad_value(
                "seam entities are not sorted and unique",
            ));
        }
        let n = r.length()?;
        let mut touches = BTreeMap::new();
        for _ in 0..n {
            let key = (load_entity(r)?, load_entity(r)?);
            touches.insert(key, r.f32()?);
        }
        let world: World = r.state()?;
        let count = world.body_count();
        let in_world = |id: BodyId| id.raw() >= 0 && id.index() < count;
        let links_ok = controllers
            .iter()
            .all(|c| in_world(c.stand_in_body) && c.anchor.is_none_or(|(a, _)| in_world(a)))
            && bodies.iter().all(|b| in_world(b.body));
        if !links_ok {
            return Err(DetStateError::bad_value(
                "seam link names a body outside the world",
            ));
        }
        let mut seam = Seam::from_parts(world, params);
        seam.controllers = controllers;
        seam.bodies = bodies;
        seam.touches = touches;
        Ok(seam)
    }
}

impl StateHash for Seam {
    /// Parameters, controllers, seam bodies, touch streaks and the solver world, in that order.
    fn hash_into(&self, mix: &mut Mix) {
        let _span = tracing::trace_span!("phys_seam.hash").entered();
        self.params.hash_into(mix);
        mix.u64(self.controllers.len() as u64);
        for c in &self.controllers {
            c.hash_into(mix);
        }
        mix.u64(self.bodies.len() as u64);
        for b in &self.bodies {
            hash_entity(b.entity, mix);
            hash_body(b.body, mix);
            hash_shape(b.shape, mix);
        }
        mix.u64(self.touches.len() as u64);
        for (&(c, o), &speed) in &self.touches {
            hash_entity(c, mix);
            hash_entity(o, mix);
            mix.f32(speed);
        }
        self.world.hash_into(mix);
    }
}
