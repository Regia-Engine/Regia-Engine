// SPDX-License-Identifier: MPL-2.0
//! Adapter from the lag-compensation types to the ECS-free hit history of the solver crate
//! (`regia_detsim::history`, ADR-14330).
//!
//! [`LagCompHistory`](super::LagCompHistory) is the ECS server ring: it records from components and
//! answers queries against live entities. A game that runs its simulation outside the ECS (a
//! rollback client, a headless lockstep sim, a replay tool) keeps a
//! [`HitHistory`](regia_detsim::history::HitHistory) instead and saves it in its state container.
//! These functions convert the network and scene types into the history's own, so both paths take
//! the same shapes and view ticks:
//!
//! | From | To |
//! |---|---|
//! | [`NetTick`], [`NetTickFrac`], a view tick `f64` | [`HitTime`] |
//! | glam `Vec3` / `Quat`, a scene `Transform` | solver `Vec3` / `Quaternion` / `Transform` |
//! | [`HitShapeKind`], a root-attached [`HitShape`] | [`HitVolume`], [`HitPart`] |
//! | `regia_core` [`Ray`] | [`HitRay`] |
//! | [`NetId`] | the history's `u64` entity id |
//!
//! The history copies values only: it holds no entity, no component and no reference into the
//! ECS. Joint-attached shapes need a skeleton pose the history does not have; [`hit_part`] refuses
//! them and the game records each joint shape's posed offset itself.

use glam::{Quat, Vec3};
use regia_core::math::Ray;
use regia_detsim::history::{
    HitPart, HitRay, HitTime, HitVolume, Quaternion, Transform as PhysTransform, Vec3 as PhysVec3,
};
use regia_scene::transform::Transform;

use super::{HitAttach, HitShape, HitShapeKind};
use crate::model::{NetId, NetTick, NetTickFrac};

/// The history id of a network entity.
pub const fn entity_id(id: NetId) -> u64 {
    id.0 as u64
}

/// The network entity of a history id, when it fits a [`NetId`].
pub fn net_id(id: u64) -> Option<NetId> {
    u32::try_from(id).ok().map(NetId)
}

/// The history time of a whole server tick.
pub const fn hit_time_at(tick: NetTick) -> HitTime {
    HitTime::at(tick.0 as u64)
}

/// The history time of a fractional server tick; `None` when it is negative or not finite.
pub fn hit_time(tick: NetTickFrac) -> Option<HitTime> {
    view_hit_time(tick.0)
}

/// The history time of a view tick as [`NetViewTick::tick`](crate::NetViewTick) holds it; `None`
/// when it is negative, not finite or past `u32::MAX` ticks.
pub fn view_hit_time(tick: f64) -> Option<HitTime> {
    if !tick.is_finite() || tick < 0.0 || tick > u32::MAX as f64 {
        return None;
    }
    // The cast truncates toward zero, which for a non-negative tick is the floor.
    let whole = tick as u64;
    let frac = (tick - whole as f64) as f32;
    // A fraction just under 1 in f64 can round up to 1.0 in f32: that is the next whole tick.
    if frac >= 1.0 {
        return Some(HitTime::at(whole + 1));
    }
    HitTime::new(whole, frac)
}

/// A glam vector as a solver vector.
pub const fn vec3(v: Vec3) -> PhysVec3 {
    PhysVec3 {
        x: v.x,
        y: v.y,
        z: v.z,
    }
}

/// A solver vector as a glam vector.
pub const fn glam_vec3(v: PhysVec3) -> Vec3 {
    Vec3::new(v.x, v.y, v.z)
}

/// A glam rotation as a solver quaternion (same components, `xyz` the vector part, `w` the scalar).
pub fn quat(q: Quat) -> Quaternion {
    Quaternion {
        v: PhysVec3 {
            x: q.x,
            y: q.y,
            z: q.z,
        },
        s: q.w,
    }
}

/// A solver quaternion as a glam rotation.
pub const fn glam_quat(q: Quaternion) -> Quat {
    Quat::from_xyzw(q.v.x, q.v.y, q.v.z, q.s)
}

/// A pose from a translation and a rotation.
pub fn pose(translation: Vec3, rotation: Quat) -> PhysTransform {
    PhysTransform {
        p: vec3(translation),
        q: quat(rotation),
    }
}

/// A scene transform as a pose; the scale is dropped (hit shapes are sized in metres, spec 75).
pub fn scene_pose(t: &Transform) -> PhysTransform {
    pose(t.translation, t.rotation)
}

/// A hit shape's geometry as a hit volume.
pub const fn hit_volume(kind: HitShapeKind) -> HitVolume {
    match kind {
        HitShapeKind::Sphere { radius } => HitVolume::Sphere { radius },
        HitShapeKind::Capsule { radius, half_height } => HitVolume::Capsule { radius, half_height },
        HitShapeKind::Box { half_extents } => HitVolume::Box {
            half_extents: vec3(half_extents),
        },
    }
}

/// A root-attached hit shape as a hit part carrying the game's `tag`; `None` for a joint-attached
/// shape or one whose size or offset is not valid.
pub fn hit_part(shape: &HitShape, tag: u32) -> Option<HitPart> {
    if !matches!(shape.attach, HitAttach::Root) || !shape.kind.is_valid() {
        return None;
    }
    let offset = scene_pose(&shape.offset);
    let part = HitPart::new(hit_volume(shape.kind), tag).at(offset);
    part.is_valid().then_some(part)
}

/// A ray as a hit ray of length `max_distance`; `None` for a zero or non-finite direction or a
/// negative or non-finite length.
pub fn hit_ray(ray: &Ray, max_distance: f32) -> Option<HitRay> {
    HitRay::new(vec3(ray.origin), vec3(ray.direction), max_distance)
}

#[cfg(test)]
mod tests;
