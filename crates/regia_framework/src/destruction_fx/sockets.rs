// SPDX-License-Identifier: MPL-2.0
//! Finite VFX emitters attached to a moving host piece.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use regia_app::prelude::*;
use regia_core::math::{Affine3A, Vec3};
use regia_scene::Transform;
use regia_vfx::VfxScene;

use super::HostChunkSocket;
use crate::destruction_draw::{DestructionDrawSet, HostChunk, remaining_fraction};

pub(super) fn install(app: &mut App) {
    app.add_systems(
        Update,
        follow_sockets
            .in_set(DestructionDrawSet)
            .before(regia_vfx::plugin::tick_vfx_scene),
    );
}

struct Playing {
    instance: u64,
    system: String,
    seed: u64,
    parent: Entity,
    broken_at: Duration,
}

fn follow_sockets(
    time: Res<Time>,
    scene: Option<ResMut<VfxScene>>,
    chunks: Query<&HostChunk>,
    sockets: Query<(Entity, &HostChunkSocket, &ChildOf, &Transform)>,
    hierarchy: Query<(Option<&Transform>, Option<&ChildOf>)>,
    mut playing: Local<BTreeMap<Entity, Playing>>,
    mut ancestors: Local<HashSet<Entity>>,
) {
    let _span = tracing::debug_span!("follow_host_chunk_sockets").entered();
    let Some(mut scene) = scene else {
        playing.clear();
        return;
    };
    let now = time.elapsed();
    playing.retain(|&entity, old| {
        let keep = sockets.get(entity).is_ok_and(|(_, socket, parent, _)| {
            parent.parent() == old.parent
                && socket.system == old.system
                && socket.seed == old.seed
                && chunks.get(old.parent).is_ok_and(|host| {
                    host.broken_at == old.broken_at
                        && remaining_fraction(now, host.broken_at, socket.lifetime_secs) > 0.0
                })
        });
        if !keep {
            scene.stop(old.instance);
        }
        keep
    });
    for (entity, socket, parent, pose) in &sockets {
        let Ok(host) = chunks.get(parent.parent()) else {
            continue;
        };
        let k = remaining_fraction(now, host.broken_at, socket.lifetime_secs);
        if k <= 0.0 {
            continue;
        }
        let Some(world_pose) = socket_pose(pose, parent.parent(), &hierarchy, &mut ancestors) else {
            if let Some(old) = playing.remove(&entity) {
                scene.stop(old.instance);
            }
            continue;
        };
        let origin = Vec3::from(world_pose.translation);
        let forward = world_pose
            .transform_vector3(Vec3::NEG_Z)
            .normalize_or(Vec3::NEG_Z);
        let up = world_pose.transform_vector3(Vec3::Y).normalize_or(Vec3::Y);
        let active = match playing.entry(entity) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let Some(id) = scene.spawn(&socket.system, origin, forward, socket.seed) else {
                    continue;
                };
                entry.insert(Playing {
                    instance: id,
                    system: socket.system.clone(),
                    seed: socket.seed,
                    broken_at: host.broken_at,
                    parent: parent.parent(),
                })
            }
        };
        if let Some(instance) = scene.instance_mut(active.instance) {
            instance.set_oriented_transform(origin, forward, up, time.delta_secs());
            instance.set_intensity(k);
        }
    }
}

/// Compose the current local poses before VFX schedules new particles. Global transform
/// propagation runs later in the frame. Reuse the visited set to reject malformed cycles.
fn socket_pose(
    pose: &Transform,
    mut ancestor: Entity,
    hierarchy: &Query<(Option<&Transform>, Option<&ChildOf>)>,
    ancestors: &mut HashSet<Entity>,
) -> Option<Affine3A> {
    let mut world_pose = pose.compute_affine();
    ancestors.clear();
    while ancestors.insert(ancestor) {
        let (local, parent) = hierarchy.get(ancestor).ok()?;
        if let Some(local) = local {
            world_pose = local.compute_affine() * world_pose;
        }
        let Some(parent) = parent else {
            return (world_pose.matrix3.is_finite() && world_pose.translation.is_finite())
                .then_some(world_pose);
        };
        ancestor = parent.parent();
    }
    None
}
