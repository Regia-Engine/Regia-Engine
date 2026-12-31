// SPDX-License-Identifier: MPL-2.0
//! Draws [`MeshPaint`]: swaps each painted part's mesh for a painted copy, and back.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use regia_app::prelude::*;
use regia_ecs::ecs::change_detection::Tick;

use super::{MeshPaint, PaintFrame, pack_rgba8, resolve_paint, with_colors};
use crate::lightmap::{AppliedLightmapReceiver, MeshPartOf};
use crate::runtime::{CpuMesh, MeshRenderer};

/// On a drawn part of a painted mesh: the mesh it had, the mesh it draws, and the [`MeshPaint`]
/// change tick the copy was built from. Never saved.
#[derive(Component, Clone, Debug)]
pub struct PaintedPart {
    /// The entity that carries the [`MeshPaint`].
    pub owner: Entity,
    /// The part's own mesh (the shared asset mesh).
    pub base: Arc<CpuMesh>,
    /// The mesh the part draws while painted (`base` when no layer matches it).
    pub painted: Arc<CpuMesh>,
    /// The owner's `MeshPaint` change tick when `painted` was built.
    pub tick: Tick,
}

/// How one entity's paint met its meshes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PaintStatus {
    /// Parts drawing their layer color for color.
    pub exact: usize,
    /// Parts whose colors were matched by position, because the mesh is not the one painted (a
    /// cooked or re-exported mesh).
    pub moved: usize,
    /// Painted layers no part matches. They are kept in the component and not drawn.
    pub stale: Vec<usize>,
    /// Parts with a layer whose mesh keeps no CPU vertices (a [`crate::counted_mesh`]): they draw
    /// their own colors.
    pub without_vertices: usize,
}

/// The outcome of the last sync of every entity with a [`MeshPaint`].
#[derive(Resource, Clone, Debug, Default)]
pub struct MeshPaintReport {
    /// Per painted entity: which layers draw.
    pub owners: BTreeMap<Entity, PaintStatus>,
}

/// The mesh `part` draws, seen through a lightmap receiver mesh, which is a copy of it with a
/// second UV set.
fn drawn_mesh(world: &World, part: Entity) -> Option<&Arc<CpuMesh>> {
    let drawn = &world.get::<MeshRenderer>(part)?.mesh;
    Some(
        world
            .get::<AppliedLightmapReceiver>(part)
            .and_then(|applied| applied.source_of(drawn))
            .unwrap_or(drawn),
    )
}

/// Makes `part` draw `mesh`. A lightmap receiver on it is released first; the receiver system
/// builds it again from the new mesh in the same frame.
fn draw(world: &mut World, part: Entity, mesh: &Arc<CpuMesh>) {
    let Ok(mut entity) = world.get_entity_mut(part) else {
        return;
    };
    crate::lightmap::release_receiver(&mut entity);
    if let Some(mut renderer) = entity.get_mut::<MeshRenderer>() {
        renderer.mesh = Arc::clone(mesh);
    }
}

/// Whether `mesh` already carries exactly `colors` over `base`.
fn same_colors(mesh: &CpuMesh, colors: &[u32]) -> bool {
    mesh.vertices.len() == colors.len()
        && mesh
            .vertices
            .iter()
            .zip(colors)
            .all(|(vertex, &color)| pack_rgba8(vertex.color) == color)
}

/// Brings every drawn part in line with its owner's [`MeshPaint`]: builds painted copies for
/// owners whose paint changed or one of whose meshes was replaced, and puts the own mesh back on
/// parts whose owner lost its paint. `parts` lists an owner's drawn parts with their index;
/// `frame` is the orientation of their meshes. Returns how many parts changed.
///
/// A layer without samples that fits its mesh by count gets them here, so the next save stores
/// them; that is not an edit and does not mark the component changed.
pub fn sync_mesh_paint_with(
    world: &mut World,
    frame: PaintFrame,
    parts: impl Fn(&World, Entity) -> Vec<(usize, Entity)>,
) -> usize {
    let mut owners: Vec<(Entity, Tick)> = world
        .query::<(Entity, Ref<MeshPaint>)>()
        .iter(world)
        .map(|(entity, paint)| (entity, paint.last_changed()))
        .collect();
    owners.sort_unstable_by_key(|(entity, _)| *entity);
    let mut changed = 0usize;
    for (owner, tick) in owners {
        changed += sync_owner(world, owner, tick, frame, &parts(world, owner));
    }
    let orphans: Vec<(Entity, PaintedPart)> = world
        .query::<(Entity, &PaintedPart)>()
        .iter(world)
        .filter(|(_, painted)| world.get::<MeshPaint>(painted.owner).is_none())
        .map(|(part, painted)| (part, painted.clone()))
        .collect();
    for (part, painted) in orphans {
        if drawn_mesh(world, part).is_some_and(|drawn| Arc::ptr_eq(drawn, &painted.painted))
            && !Arc::ptr_eq(&painted.painted, &painted.base)
        {
            draw(world, part, &painted.base);
        }
        if let Ok(mut entity) = world.get_entity_mut(part) {
            entity.remove::<PaintedPart>();
        }
        changed += 1;
    }
    if let Some(mut report) = world.remove_resource::<MeshPaintReport>() {
        report
            .owners
            .retain(|owner, _| world.get::<MeshPaint>(*owner).is_some());
        world.insert_resource(report);
    }
    if changed > 0 {
        // A later edit in this same tick would carry the tick just recorded and look unchanged.
        world.increment_change_tick();
    }
    changed
}

fn sync_owner(
    world: &mut World,
    owner: Entity,
    tick: Tick,
    frame: PaintFrame,
    parts: &[(usize, Entity)],
) -> usize {
    let mut settled = true;
    let mut bases: Vec<(usize, Entity, Arc<CpuMesh>)> = Vec::with_capacity(parts.len());
    for &(index, part) in parts {
        let Some(drawn) = drawn_mesh(world, part) else {
            continue;
        };
        let ours = world
            .get::<PaintedPart>(part)
            .filter(|painted| Arc::ptr_eq(&painted.painted, drawn));
        settled &= ours.is_some_and(|painted| painted.tick == tick && painted.owner == owner);
        let base = ours.map_or(drawn, |painted| &painted.base);
        bases.push((index, part, Arc::clone(base)));
    }
    if settled || bases.is_empty() {
        return 0;
    }
    let _span = tracing::info_span!("sync_mesh_paint_owner", parts = bases.len()).entered();
    let meshes: Vec<(usize, &CpuMesh)> = bases.iter().map(|(index, _, mesh)| (*index, &**mesh)).collect();
    let Some(paint) = world.get::<MeshPaint>(owner) else {
        return 0;
    };
    let resolved = resolve_paint(paint, &meshes, frame);
    let mut status = PaintStatus {
        stale: resolved.stale,
        without_vertices: bases
            .iter()
            .filter(|(index, _, mesh)| {
                mesh.vertices.is_empty()
                    && paint
                        .parts
                        .get(*index)
                        .is_some_and(|layer| !layer.colors.is_empty())
            })
            .count(),
        ..PaintStatus::default()
    };
    let unkeyed: Vec<usize> = bases
        .iter()
        .zip(&resolved.parts)
        .enumerate()
        .filter_map(|(at, (_, applied))| {
            let layer = applied.as_ref().filter(|applied| !applied.moved)?.layer;
            (!paint.parts[layer].is_keyed()).then_some(at)
        })
        .collect();
    if !paint.is_supported() {
        tracing::warn!(
            target: "regia_render",
            entity = %owner,
            "mesh paint has format_version {}, newer than this engine's; the mesh draws its own colors",
            paint.format_version
        );
    } else if !status.stale.is_empty() {
        tracing::warn!(
            target: "regia_render",
            entity = %owner,
            "mesh paint layers {:?} match no part of the mesh and are not drawn",
            status.stale
        );
    }
    if !unkeyed.is_empty()
        && let Some(mut paint) = world.get_mut::<MeshPaint>(owner)
    {
        let paint = paint.bypass_change_detection();
        for at in unkeyed {
            let (index, _, mesh) = &bases[at];
            paint.parts[*index].key_to(mesh);
        }
        // With samples the data has the current version's content.
        paint.format_version = super::MESH_PAINT_FORMAT_VERSION;
    }
    let mut changed = 0usize;
    for ((_, part, base), applied) in bases.into_iter().zip(resolved.parts) {
        let current = world.get::<PaintedPart>(part);
        let painted = match &applied {
            None => Arc::clone(&base),
            Some(applied) => {
                status.exact += usize::from(!applied.moved);
                status.moved += usize::from(applied.moved);
                // A sibling's change leaves this part's copy as it is, so it is not uploaded again.
                match current {
                    Some(old)
                        if Arc::ptr_eq(&old.base, &base) && same_colors(&old.painted, &applied.colors) =>
                    {
                        Arc::clone(&old.painted)
                    }
                    _ => Arc::new(with_colors(&base, &applied.colors)),
                }
            }
        };
        if !drawn_mesh(world, part).is_some_and(|drawn| Arc::ptr_eq(drawn, &painted)) {
            draw(world, part, &painted);
        }
        if let Ok(mut entity) = world.get_entity_mut(part) {
            entity.insert(PaintedPart {
                owner,
                base,
                painted,
                tick,
            });
        }
        changed += 1;
    }
    world
        .get_resource_or_init::<MeshPaintReport>()
        .owners
        .insert(owner, status);
    changed
}

/// Whether any entity is painted or still draws a painted copy.
pub(crate) fn mesh_paint_in_use(
    paint: Query<'_, '_, (), With<MeshPaint>>,
    painted: Query<'_, '_, (), With<PaintedPart>>,
) -> bool {
    !paint.is_empty() || !painted.is_empty()
}

/// Draws the [`MeshPaint`] of every placed mesh in a game world (`Render` schedule, before
/// [`crate::lightmap::apply_lightmap_receivers`] and the frame extraction). The entity's own
/// [`MeshRenderer`] is part 0; every [`MeshPartOf`] entity is the part it names. A mesh the game
/// puts on a part later is painted on the next frame, and removing the component puts the own
/// meshes back. [`PaintFrame`] states the orientation of the drawn meshes (cooked by default).
pub fn sync_runtime_mesh_paint(world: &mut World) {
    let _span = tracing::info_span!("sync_mesh_paint").entered();
    let mut parts: HashMap<Entity, Vec<(usize, Entity)>> = HashMap::new();
    let mut query = world.query::<(Entity, &MeshPartOf)>();
    for (entity, part) in query.iter(world) {
        if entity != part.owner && world.get::<MeshPaint>(part.owner).is_some() {
            parts
                .entry(part.owner)
                .or_default()
                .push((part.part as usize, entity));
        }
    }
    let frame = world.get_resource::<PaintFrame>().copied().unwrap_or_default();
    sync_mesh_paint_with(world, frame, |world, owner| {
        let mut own = parts.get(&owner).cloned().unwrap_or_default();
        if world.get::<MeshRenderer>(owner).is_some() {
            let index = world
                .get::<MeshPartOf>(owner)
                .map_or(0, |part| part.part as usize);
            own.push((index, owner));
        }
        own.sort_unstable();
        own
    });
}
