// SPDX-License-Identifier: MPL-2.0
// Original code (spec 55 §§ 2.2, 2.4, 11.7).

//! Where the body under a garment is: the joints of its character and the colliders on them.

use std::sync::Arc;

use regia_animation::{Skeleton, SkinnedMesh};
use regia_core::math::{Affine3A, Mat4};
use regia_ecs::ecs::system::SystemParam;
use regia_ecs::prelude::*;
use regia_ecs::spawn_order::SpawnOrder;
use regia_physics::PhysicsPose;
use regia_physics::cloth::garment::GarmentError;
use regia_physics::cloth::garment::build::{BodyPose, GarmentSkeleton};
use regia_physics::cloth::preview::BodyProxy;
use regia_scene::GlobalTransform;

use super::super::{
    ClothBodyProxy, SkinOwner, hierarchy_root, iso_of, proxy_shape, skinned_owner, spawn_key, world_of,
};
use crate::ragdoll::{Ragdoll, RagdollBodies, RagdollMode};

/// Everything a garment reads of the character that wears it.
#[derive(SystemParam)]
pub(super) struct Characters<'w, 's> {
    owners: Query<'w, 's, SkinOwner>,
    skinned: Query<'w, 's, (), With<SkinnedMesh>>,
    ragdolls: Query<'w, 's, (&'static Ragdoll, &'static RagdollBodies)>,
    bodies: Query<'w, 's, &'static PhysicsPose>,
    transforms: Query<'w, 's, &'static GlobalTransform>,
    parents: Query<'w, 's, &'static ChildOf>,
}

/// One proxy on a character: the entity, the joint it sits on and what it was when it was picked.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ProxySource {
    entity: Entity,
    joint: usize,
    proxy: ClothBodyProxy,
}

impl Characters<'_, '_> {
    /// The character of a garment: `named` when it has a [`SkinnedMesh`], else the nearest one from
    /// `entity` up.
    pub(super) fn owner(&self, entity: Entity, named: Option<Entity>) -> Option<Entity> {
        match named {
            Some(named) => self.skinned.contains(named).then_some(named),
            None => skinned_owner(entity, &self.parents, &self.skinned),
        }
    }

    /// The top of the hierarchy of `entity`, which stands for the character.
    pub(super) fn root(&self, entity: Entity) -> Entity {
        hierarchy_root(entity, &self.parents)
    }

    /// Whether `entity` or one of its ancestors is in `set`.
    pub(super) fn under_any(&self, entity: Entity, set: &[Entity]) -> bool {
        let mut at = entity;
        loop {
            if set.contains(&at) {
                return true;
            }
            match self.parents.get(at) {
                Ok(parent) => at = parent.parent(),
                Err(_) => return false,
            }
        }
    }

    /// The skeleton of `owner`.
    pub(super) fn skeleton(&self, owner: Entity) -> Option<&Arc<Skeleton>> {
        self.owners.get(owner).ok().map(|(mesh, _, _)| &mesh.skeleton)
    }

    /// World transform of the entity whose root motion the garment feels.
    pub(super) fn root_world(&self, entity: Entity, owner: Option<Entity>) -> Affine3A {
        world_of(self.transforms.get(owner.unwrap_or(entity)).ok())
    }

    /// The body under the garment on `entity` now. `None` while the character has no pose yet.
    pub(super) fn pose(&self, entity: Entity, owner: Option<Entity>) -> Option<BodyPose> {
        let mut joints = Vec::new();
        if let Some(owner) = owner {
            self.joint_worlds(owner, &mut joints)?;
        }
        Some(BodyPose {
            root: iso_of(self.root_world(entity, owner)),
            joints,
        })
    }

    /// World matrix of every joint of `owner`: the shown palette, and the rigid bodies of a ragdoll
    /// that nothing but physics moves.
    fn joint_worlds(&self, owner: Entity, out: &mut Vec<Affine3A>) -> Option<()> {
        let (mesh, world, palette) = self.owners.get(owner).ok()?;
        let inverse_binds = &mesh.skeleton.inverse_bind_matrices;
        match palette.filter(|palette| palette.matrices.len() == inverse_binds.len()) {
            Some(palette) => out.extend(palette.matrices.iter().zip(inverse_binds).map(
                |(palette, inverse_bind)| {
                    world.0 * Affine3A::from_mat4(*palette) * Affine3A::from_mat4(*inverse_bind).inverse()
                },
            )),
            None => {
                if mesh.joints.len() != inverse_binds.len() {
                    return None;
                }
                for joint in &mesh.joints {
                    out.push(self.transforms.get(*joint).ok()?.0);
                }
            }
        }
        self.follow_ragdoll(owner, &mesh.skeleton, out);
        out.iter().all(|joint| joint.is_finite()).then_some(())
    }

    /// Puts the joints of a limp or active ragdoll on the bodies this fixed step left, one frame before
    /// the palette shows them, and carries the joints without a body along with their parent. Every
    /// other mode shows a blend of animation and physics, which the palette holds.
    fn follow_ragdoll(&self, owner: Entity, skeleton: &Skeleton, joints: &mut [Affine3A]) {
        let Ok((ragdoll, bodies)) = self.ragdolls.get(owner) else {
            return;
        };
        if !matches!(ragdoll.mode, RagdollMode::Limp | RagdollMode::Active) || bodies.recovering() {
            return;
        }
        let mut simulated = vec![None; joints.len()];
        for (index, body) in bodies.bodies.iter().enumerate() {
            if bodies.bone_weight(index) >= 1.0
                && let Ok(pose) = self.bodies.get(body.entity)
                && let Some(slot) = simulated.get_mut(body.joint as usize)
            {
                *slot = Some((pose.rotation, pose.translation));
            }
        }
        let shown = joints.to_vec();
        for (index, body) in simulated.into_iter().enumerate() {
            if let Some((rotation, translation)) = body {
                let (scale, _, _) = shown[index].to_scale_rotation_translation();
                joints[index] = Affine3A::from_scale_rotation_translation(scale, rotation, translation);
            } else if let Some(parent) = skeleton.parents.get(index).copied().flatten() {
                // Parents come before their children.
                let parent = parent as usize;
                if parent < index && joints[parent] != shown[parent] {
                    joints[index] = joints[parent] * shown[parent].inverse() * shown[index];
                }
            }
        }
    }

    /// The colliders of the body of `owner` that `wanted` names (all when it is empty), in the order they
    /// arrived in the world.
    pub(super) fn proxies(
        &self,
        owner: Entity,
        wanted: &[String],
        proxies: &Query<(Entity, Ref<ClothBodyProxy>, &GlobalTransform)>,
        order: Option<&SpawnOrder<ClothBodyProxy>>,
    ) -> (Vec<ProxySource>, Vec<(String, BodyProxy)>) {
        let Ok((mesh, _, _)) = self.owners.get(owner) else {
            return Default::default();
        };
        let root = self.root(owner);
        let mut found: Vec<_> = proxies
            .iter()
            .filter(|(_, proxy, _)| wanted.is_empty() || wanted.contains(&proxy.name))
            .filter_map(|(entity, proxy, world)| {
                let (joint, frame) = self.joint_of(entity, owner, root, &mesh.joints)?;
                Some((spawn_key(order, entity), entity, joint, frame, proxy, world))
            })
            .collect();
        found.sort_by_key(|(key, ..)| *key);
        let mut sources = Vec::with_capacity(found.len());
        let mut placed = Vec::with_capacity(found.len());
        for (at, (_, entity, joint, frame, proxy, world)) in found.into_iter().enumerate() {
            let Some(joint_name) = mesh.skeleton.joint_names.get(joint) else {
                continue;
            };
            let name = if wanted.is_empty() {
                // Every collider of the body: names need not be unique, or there at all.
                format!("{}#{at}", proxy.name)
            } else {
                proxy.name.clone()
            };
            let shape = proxy_shape(&proxy, frame.inverse() * world.0);
            sources.push(ProxySource {
                entity,
                joint,
                proxy: (*proxy).clone(),
            });
            placed.push((
                name,
                BodyProxy {
                    joint: joint_name.clone(),
                    shape,
                    friction: proxy.friction,
                },
            ));
        }
        (sources, placed)
    }

    /// The joint that carries `entity` and that joint's world matrix: the entity itself, its nearest
    /// ancestor that is a joint or a ragdoll body, else the first joint when the entity is part of
    /// the character.
    fn joint_of(
        &self,
        entity: Entity,
        owner: Entity,
        root: Entity,
        joints: &[Entity],
    ) -> Option<(usize, Affine3A)> {
        let bodies = self.ragdolls.get(owner).ok().map(|(_, bodies)| bodies);
        let mut at = entity;
        loop {
            let joint = joints.iter().position(|joint| *joint == at).or_else(|| {
                bodies?
                    .bodies
                    .iter()
                    .find(|body| body.entity == at)
                    .map(|body| body.joint as usize)
            });
            if let Some(joint) = joint {
                return Some((joint, self.transforms.get(at).ok()?.0));
            }
            match self.parents.get(at) {
                Ok(parent) => at = parent.parent(),
                Err(_) => break,
            }
        }
        (at == root).then_some(())?;
        let first = joints.first()?;
        Some((0, self.transforms.get(*first).ok()?.0))
    }
}

/// The joints of `skeleton` as a garment binds to them.
pub(super) fn garment_skeleton(skeleton: &Skeleton) -> Result<GarmentSkeleton, GarmentError> {
    GarmentSkeleton::new(
        skeleton
            .joint_names
            .iter()
            .cloned()
            .zip(
                skeleton
                    .inverse_bind_matrices
                    .iter()
                    .map(|m: &Mat4| Affine3A::from_mat4(*m)),
            )
            .collect(),
    )
}
