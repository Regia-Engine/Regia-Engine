// SPDX-License-Identifier: MPL-2.0
//! Authored collision of scattered meshes (ADR-17161).
//!
//! A mesh whose glTF carries `collision_*` proxies (a tree with trunk and branch capsules) collides
//! as those proxies, not as the sphere [`bake_scenery_colliders`](super::colliders::bake_scenery_colliders)
//! fits to its extents: a sphere would close the air between the branches.
//! [`bake_scenery`](super::colliders::bake_scenery) returns the mesh's
//! [`CookedCollisionSet`] once and one [`SceneryProxyInstance`] per placed instance, in the pose the
//! field draws it.
//!
//! The pose is written out in scalar `f32` with the deterministic sine and cosine of
//! `regia_core::math`, so every host bakes the same bits.

use std::cmp::Ordering;

use regia_asset::{CookedCollisionGeometry, CookedCollisionSet};
use regia_core::math::{Quat, Vec3, det_sin_cos};
use regia_scene::Transform;

use super::colliders::SceneryCollider;
use super::field::{ScatterMeshAsset, seat_of, seat_points};
use super::placement::PlacedInstance;
use super::set::ScatterClass;

/// How a mesh sits in the ground at unit scale: what the field buries it by.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MeshSeat {
    /// XZ radius of the lowest fifth of the mesh about its pivot, metres.
    pub footprint_radius: f32,
    /// Height along Y (`max − min`), metres.
    pub height: f32,
}

impl MeshSeat {
    /// The seat of the drawn vertices `points`; `None` when there are none.
    #[must_use]
    pub fn from_points(points: &[[f32; 3]]) -> Option<Self> {
        (!points.is_empty()).then(|| seat_of(points))
    }

    /// The seat of `asset`, bit for bit the one the field draws it with; `None` when LOD 0 has no
    /// vertex.
    #[must_use]
    pub fn from_asset(asset: &ScatterMeshAsset) -> Option<Self> {
        asset.lods.first().filter(|lod| !lod.vertices.is_empty())?;
        Self::from_points(&seat_points(asset))
    }
}

/// The authored collision of one scatter mesh, as [`bake_scenery`](super::colliders::bake_scenery)
/// takes it.
#[derive(Clone, Debug, PartialEq)]
pub struct SceneryProxy {
    /// How the mesh sits in the ground.
    pub seat: MeshSeat,
    /// The glTF's cooked `collision` sub-asset.
    pub set: CookedCollisionSet,
}

/// The collision set of a mesh that at least one baked instance uses.
#[derive(Clone, Debug, PartialEq)]
pub struct SceneryProxyMesh {
    /// The mesh path the scatter set names.
    pub mesh: String,
    /// Its proxies at unit scale, in the mesh's frame (mirrored in X with
    /// [`mirror_x`](super::colliders::SceneryColliderSettings::mirror_x)).
    pub set: CookedCollisionSet,
}

/// One placed instance of a [`SceneryProxyMesh`]: a point `p` of the set stands at
/// `translation + rotation · (scale · p)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SceneryProxyInstance {
    /// Index into [`SceneryBake::meshes`].
    pub mesh: u32,
    /// World position of the mesh pivot, metres.
    pub translation: [f32; 3],
    /// Unit rotation, `[x, y, z, w]`.
    pub rotation: [f32; 4],
    /// Uniform scale.
    pub scale: f32,
}

impl SceneryProxyInstance {
    /// Position, rotation and scale as a [`Transform`]. A physics collider takes no scale from its
    /// entity: build it from the set at [`Self::scale`].
    #[must_use]
    pub fn transform(&self) -> Transform {
        let [x, y, z, w] = self.rotation;
        Transform {
            translation: Vec3::from_array(self.translation),
            rotation: Quat::from_xyzw(x, y, z, w),
            scale: Vec3::splat(self.scale),
        }
    }

    /// A total order: mesh, then X, Z, Y, rotation and scale.
    pub(super) fn order(&self, other: &Self) -> Ordering {
        let key = |i: &Self| {
            let [x, y, z] = i.translation;
            let [a, b, c, d] = i.rotation;
            [x, z, y, a, b, c, d, i.scale]
        };
        self.mesh.cmp(&other.mesh).then_with(|| {
            key(self)
                .iter()
                .zip(key(other))
                .map(|(a, b)| a.total_cmp(&b))
                .find(|o| o.is_ne())
                .unwrap_or(Ordering::Equal)
        })
    }
}

/// Everything [`bake_scenery`](super::colliders::bake_scenery) found.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SceneryBake {
    /// Fitted spheres of the meshes without authored collision, sorted and de-duplicated.
    pub spheres: Vec<SceneryCollider>,
    /// The collision sets in use, sorted by mesh path; each is stored once.
    pub meshes: Vec<SceneryProxyMesh>,
    /// The instances of [`Self::meshes`], sorted and de-duplicated.
    pub instances: Vec<SceneryProxyInstance>,
}

impl SceneryBake {
    /// Collision shapes over all [`Self::instances`]: what a physics world holds when every
    /// instance is in it.
    #[must_use]
    pub fn shape_count(&self) -> usize {
        self.instances
            .iter()
            .filter_map(|i| self.meshes.get(i.mesh as usize))
            .map(|m| m.set.shapes.len())
            .sum()
    }
}

fn normalized(v: [f32; 3]) -> [f32; 3] {
    let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if l > 0.0 && l.is_finite() {
        v.map(|c| c / l)
    } else {
        [0.0, 1.0, 0.0]
    }
}

/// Where the field draws `p` (its pivot, rotation and scale): buried by the class's `sink` of the
/// height plus the gap a tilted base leaves on its downhill side, then stood along `up`.
pub(super) fn seated_pose(
    p: &PlacedInstance,
    class: &ScatterClass,
    seat: MeshSeat,
) -> ([f32; 3], [f32; 4], f32) {
    let up = normalized(p.up);
    let normal = normalized(p.normal);
    let cos = (up[0] * normal[0] + up[1] * normal[1] + up[2] * normal[2]).clamp(0.2, 1.0);
    let residual_tan = (1.0 - cos * cos).sqrt() / cos;
    let height = seat.height * p.scale;
    let sink = (class.sink * height + seat.footprint_radius * p.scale * residual_tan).min(0.6 * height);
    let pivot = [0, 1, 2].map(|k| p.position[k] - up[k] * sink);
    // The shortest turn from +Y to `up` is (up.z, 0, −up.x, 1 + up.y), normalized. Straight down
    // has no shortest turn; half a turn about X is one of them.
    let w = 1.0 + up[1];
    let (a, b, w) = if w > 1e-6 {
        let l = (up[2] * up[2] + up[0] * up[0] + w * w).sqrt();
        (up[2] / l, -up[0] / l, w / l)
    } else {
        (1.0, 0.0, 0.0)
    };
    // Times the yaw (0, s, 0, c) about the mesh's own Y.
    let (s, c) = det_sin_cos(p.yaw * 0.5);
    (pivot, [a * c - b * s, w * s, a * s + b * c, w * c], p.scale)
}

/// A rotation seen in a mirror across the YZ plane.
fn mirrored_rotation([x, y, z, w]: [f32; 4]) -> [f32; 4] {
    [x, -y, -z, w]
}

/// The pose of [`seated_pose`] with X negated, for a set from [`mirrored_set`].
pub(super) fn mirrored_pose((t, r, scale): ([f32; 3], [f32; 4], f32)) -> ([f32; 3], [f32; 4], f32) {
    ([-t[0], t[1], t[2]], mirrored_rotation(r), scale)
}

/// `set` mirrored in X, in its own frame.
pub(super) fn mirrored_set(mut set: CookedCollisionSet) -> CookedCollisionSet {
    for shape in &mut set.shapes {
        shape.translation[0] = -shape.translation[0];
        shape.rotation = mirrored_rotation(shape.rotation);
        match &mut shape.geometry {
            // Symmetric about their own axes: the pose carries the whole mirror.
            CookedCollisionGeometry::Box(_)
            | CookedCollisionGeometry::Sphere(_)
            | CookedCollisionGeometry::Capsule(_) => {}
            CookedCollisionGeometry::Convex(c) => c.points.iter_mut().for_each(|p| p[0] = -p[0]),
            CookedCollisionGeometry::TriMesh(m) => {
                m.vertices.iter_mut().for_each(|p| p[0] = -p[0]);
                // A mirror flips the winding: swap two corners to keep faces outward.
                m.indices.iter_mut().for_each(|t| t.swap(1, 2));
            }
        }
    }
    set
}
