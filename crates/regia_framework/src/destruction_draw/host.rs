// SPDX-License-Identifier: MPL-2.0
//! Presentation of independently posed pieces of a cooked fracture set.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use regia_app::prelude::*;
use regia_render::{MeshRenderer, MeshUv1, RenderOverride};
use regia_scene::Transform;
use serde::{Deserialize, Serialize};

use super::box_cut::{HeatSteps, tick_box_cut_cache};
use super::{DestructionDrawSet, DestructionMeshSet, DestructionMeshes, clamp_lod, despawn_all};

/// Draws one cooked piece at the entity's transform. Its local coordinates are the cooked asset's
/// coordinates. For a centroid-based pose, parent this entity under the pose with a local
/// translation of minus the cooked centroid. Removing the component also retires its draws.
#[derive(Component, Reflect, Clone, Debug, Default, PartialEq, Eq)]
#[reflect(Component, Default)]
#[require(Transform)]
pub struct HostChunk {
    /// Name registered in [`DestructionMeshes`].
    pub asset: String,
    /// Zero-based index into the mesh set's chunks.
    pub chunk: u32,
    /// Requested LOD, clamped to the last available level.
    pub lod: u8,
    /// Break instant on the [`Time::elapsed`] gameplay clock.
    pub broken_at: Duration,
}

/// Cut-face emission from the break instant until the piece cools.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct BreakHeat {
    /// Fresh, additive display-linear RGB, clamped per channel to 0–1.
    pub heat_emissive: [f32; 3],
    /// Duration of the linear fade. Nonpositive or nonfinite durations disable the effect.
    pub heat_seconds: f32,
}

/// Break heat by registered mesh set name. A missing row leaves the cut material as authored.
#[derive(Resource, Debug, Default)]
pub struct HostChunkHeat(pub BTreeMap<String, BreakHeat>);

/// A surface or cut draw owned by the plugin. Its direct parent is the [`HostChunk`].
#[derive(Component, Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostChunkDraw {
    /// Effective, clamped LOD.
    pub lod: u8,
    /// Whether this draw uses the set's cut material.
    pub cut: bool,
}

pub(super) fn install(app: &mut App) {
    app.register_type::<HostChunk>()
        .init_resource::<HostChunkHeat>()
        .add_systems(
            Update,
            (tick_box_cut_cache, sync_host_chunks, cool_cut_faces)
                .chain()
                .in_set(DestructionDrawSet),
        );
}

struct DrawnChunk {
    set: Arc<DestructionMeshSet>,
    chunk: u32,
    lod: u8,
    parts: Vec<Entity>,
}

fn sync_host_chunks(
    mut commands: Commands,
    meshes: Res<DestructionMeshes>,
    hosts: Query<(Entity, &HostChunk)>,
    mut drawn: Local<BTreeMap<Entity, DrawnChunk>>,
) {
    let _span = tracing::debug_span!("sync_host_chunks").entered();
    drawn.retain(|&entity, old| {
        let keep = hosts.get(entity).is_ok_and(|(_, host)| {
            host.chunk == old.chunk
                && host.lod == old.lod
                && meshes
                    .get(&host.asset)
                    .is_some_and(|set| Arc::ptr_eq(set, &old.set))
        });
        if !keep {
            despawn_all(&mut commands, &old.parts);
        }
        keep
    });
    for (entity, host) in &hosts {
        let std::collections::btree_map::Entry::Vacant(entry) = drawn.entry(entity) else {
            continue;
        };
        let Some(set) = meshes.get(&host.asset) else {
            continue;
        };
        let Some(chunk) = set.chunks.get(host.chunk as usize) else {
            continue;
        };
        let Some(lod) = clamp_lod(Some(chunk), host.lod) else {
            continue;
        };
        let parts = if let Some(box_cut) = meshes.get_box_cut(&host.asset)
            && let Some(piece) = box_cut.pieces.get(host.chunk as usize)
        {
            let mut spawned = Vec::with_capacity(piece.surface_parts.len() + 1);
            for surface in &piece.surface_parts {
                let mut cmd = commands.spawn((
                    ChildOf(entity),
                    Transform::default(),
                    MeshRenderer::new(Arc::clone(&surface.mesh), Arc::clone(&surface.material)),
                    HostChunkDraw { lod, cut: false },
                ));
                if let Some(uv1) = &surface.uv1 {
                    cmd.insert(MeshUv1(Arc::clone(uv1)));
                }
                spawned.push(cmd.id());
            }
            if let Some(inner) = &piece.inner_shell {
                spawned.push(
                    commands
                        .spawn((
                            ChildOf(entity),
                            Transform::default(),
                            MeshRenderer::new(Arc::clone(inner), Arc::clone(&box_cut.cut_material)),
                            HostChunkDraw { lod, cut: true },
                        ))
                        .id(),
                );
            }
            spawned
        } else {
            chunk.lods[usize::from(lod)]
                .parts(set)
                .map(|(renderer, cut)| {
                    commands
                        .spawn((
                            ChildOf(entity),
                            Transform::default(),
                            renderer,
                            HostChunkDraw { lod, cut },
                        ))
                        .id()
                })
                .collect()
        };
        entry.insert(DrawnChunk {
            set: Arc::clone(set),
            chunk: host.chunk,
            lod: host.lod,
            parts,
        });
    }
}

pub(crate) fn remaining_fraction(now: Duration, start: Duration, seconds: f32) -> f32 {
    if !seconds.is_finite() || seconds <= 0.0 || now < start {
        return 0.0;
    }
    (1.0 - (now - start).as_secs_f32() / seconds).max(0.0)
}

fn cool_cut_faces(
    mut commands: Commands,
    time: Res<Time>,
    meshes: Res<DestructionMeshes>,
    heat: Res<HostChunkHeat>,
    heat_steps: Option<Res<HeatSteps>>,
    hosts: Query<&HostChunk>,
    mut draws: Query<(
        Entity,
        &ChildOf,
        &HostChunkDraw,
        &mut MeshRenderer,
        Option<&RenderOverride>,
    )>,
) {
    let _span = tracing::debug_span!("cool_host_cut_faces").entered();
    let stepped = heat_steps.as_deref().copied().filter(|s| s.levels > 0);
    for (entity, parent, draw, mut renderer, previous) in &mut draws {
        if !draw.cut {
            continue;
        }
        let Ok(host) = hosts.get(parent.parent()) else {
            continue;
        };
        if let Some(steps) = stepped {
            if let Some(set) = meshes.get(&host.asset) {
                let desired = match heat.0.get(&host.asset) {
                    Some(row) => {
                        let k = remaining_fraction(time.elapsed(), host.broken_at, row.heat_seconds);
                        steps.material(&set.cut_material, row, k)
                    }
                    None => Arc::clone(&set.cut_material),
                };
                if !Arc::ptr_eq(&renderer.material, &desired) {
                    renderer.material = desired;
                }
            }
            if previous.and_then(|p| p.emissive).is_some() {
                let next = RenderOverride {
                    emissive: None,
                    ..previous.copied().unwrap_or_default()
                };
                if next == RenderOverride::default() {
                    commands.entity(entity).remove::<RenderOverride>();
                } else {
                    commands.entity(entity).insert(next);
                }
            }
            continue;
        }
        let emissive = heat.0.get(&host.asset).and_then(|row| {
            let k = remaining_fraction(time.elapsed(), host.broken_at, row.heat_seconds);
            let rgb = row
                .heat_emissive
                .map(|v| if v.is_finite() { v.clamp(0.0, 1.0) * k } else { 0.0 });
            (rgb != [0.0; 3]).then_some(rgb)
        });
        if previous.and_then(|p| p.emissive) == emissive {
            continue;
        }
        let next = RenderOverride {
            emissive,
            ..previous.copied().unwrap_or_default()
        };
        if next == RenderOverride::default() {
            commands.entity(entity).remove::<RenderOverride>();
        } else {
            commands.entity(entity).insert(next);
        }
    }
}
