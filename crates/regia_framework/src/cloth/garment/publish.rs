// SPDX-License-Identifier: MPL-2.0
// Original code (spec 55 §§ 2.2, 11.7).

//! The visible sections of garments.

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_physics::cloth::asset::{bind_point, vertex_normals};
use regia_render::{LabVertex, MeshRenderer};
use regia_scene::GlobalTransform;
use tracing::debug_span;

use super::super::{drawn_triangle, live_visible_normals, publish_mesh_pair, world_of};
use super::{GarmentSim, GarmentState};

/// The buffers one publish fills.
#[derive(Default)]
pub(super) struct Scratch {
    positions: Vec<Vec3>,
    normals: Vec<Vec3>,
    vertices: Vec<LabVertex>,
    indices: Vec<u32>,
}

/// The entities that show a garment, each with the layers it shows.
fn section_targets(sim: &GarmentSim) -> Vec<(Entity, Vec<usize>)> {
    let mut targets: Vec<(Entity, Vec<usize>)> = Vec::new();
    for (index, layer) in sim.asset.layers().iter().enumerate() {
        let own = sim.layer_sections.iter().find(|(name, _)| name == layer);
        let Some(entity) = own.map(|(_, entity)| *entity).or(sim.section) else {
            continue;
        };
        match targets.iter_mut().find(|(target, _)| *target == entity) {
            Some((_, layers)) => layers.push(index),
            None => targets.push((entity, vec![index])),
        }
    }
    targets
}

/// Draws every visible garment: the positions between the last two fixed steps, carried to the
/// render vertices by their bindings, in the local space of the section's entity. A torn triangle takes its
/// render triangles with it.
pub(super) fn publish_garments(
    fixed: Option<Res<FixedTime>>,
    mut garments: Query<(&GarmentSim, &mut GarmentState)>,
    mut sections: Query<(&mut MeshRenderer, Option<&GlobalTransform>)>,
    mut scratch: Local<Scratch>,
) {
    let alpha = fixed
        .as_deref()
        .map_or(1.0, FixedTime::overstep_fraction)
        .clamp(0.0, 1.0);
    let Scratch {
        positions,
        normals,
        vertices,
        indices,
    } = &mut *scratch;
    for (sim, mut state) in &mut garments {
        if !state.is_visible() || state.output().is_empty() {
            continue;
        }
        let targets = section_targets(sim);
        if targets.is_empty() {
            continue;
        }
        let _span = debug_span!("garment_publish", vertices = state.output().len()).entered();
        let mut meshes = std::mem::take(&mut state.sections);
        meshes.retain(|(entity, _)| targets.iter().any(|(target, _)| target == entity));
        let mirrored = state.is_mirrored();
        if let (Some((asset, lod, triangles)), Some(preview)) = (state.drawn(), state.preview()) {
            positions.clear();
            positions.extend(
                state
                    .previous()
                    .iter()
                    .zip(state.output())
                    .map(|(a, b)| a.position.lerp(b.position, alpha)),
            );
            let remeshed = preview.topology_version() > 0;
            if remeshed {
                live_visible_normals(
                    positions,
                    preview.triangles(),
                    |ti| preview.triangle_visible(ti),
                    normals,
                );
            } else {
                vertex_normals(positions, triangles, normals);
            }
            if mirrored {
                normals.iter_mut().for_each(|normal| *normal = -*normal);
            }
            for (entity, layers) in targets {
                let Ok((mut renderer, world)) = sections.get_mut(entity) else {
                    continue;
                };
                let to_local = world_of(world).inverse();
                vertices.clear();
                indices.clear();
                if remeshed {
                    let uvs = preview.uvs();
                    vertices.reserve(positions.len());
                    for (i, (&position, &normal)) in positions.iter().zip(normals.iter()).enumerate() {
                        let uv = uvs.get(i).copied().unwrap_or([0.0, 0.0]);
                        vertices.push(LabVertex::from_pos_normal_uv(
                            to_local.transform_point3(position).to_array(),
                            to_local.transform_vector3(normal).normalize_or_zero().to_array(),
                            uv,
                        ));
                    }
                    let all_layers = layers.len() == asset.layers().len();
                    for (ti, &t) in preview.triangles().iter().enumerate() {
                        if !preview.triangle_visible(ti) {
                            continue;
                        }
                        let included = all_layers
                            || layers.iter().any(|&layer_idx| {
                                asset
                                    .layers()
                                    .get(layer_idx)
                                    .and_then(|name| preview.layer_particles(name))
                                    .is_some_and(|parts| parts.contains(&t[0]))
                            });
                        if included {
                            let tri = [t[0] as u32, t[1] as u32, t[2] as u32];
                            indices.extend(drawn_triangle(tri, mirrored));
                        }
                    }
                } else {
                    for section in layers
                        .iter()
                        .filter_map(|&layer| asset.lods()[lod].sections.get(layer))
                    {
                        let base = u32::try_from(vertices.len()).unwrap_or(u32::MAX);
                        vertices.extend(section.vertices.iter().map(|binding| {
                            let (position, normal) = bind_point(binding, triangles, positions, normals);
                            LabVertex::from_pos_normal_uv(
                                to_local.transform_point3(position).to_array(),
                                to_local.transform_vector3(normal).normalize_or_zero().to_array(),
                                binding.uv,
                            )
                        }));
                        let whole = |triangle: &&[u32; 3]| {
                            triangle.iter().all(|&vertex| {
                                section
                                    .vertices
                                    .get(vertex as usize)
                                    .is_none_or(|b| preview.triangle_visible(b.triangle as usize))
                            })
                        };
                        for triangle in section.indices.iter().filter(whole) {
                            indices.extend(drawn_triangle(*triangle, mirrored).map(|vertex| base + vertex));
                        }
                    }
                }
                let at = match meshes.iter().position(|(target, _)| *target == entity) {
                    Some(at) => at,
                    None => {
                        meshes.push((entity, Default::default()));
                        meshes.len() - 1
                    }
                };
                let (pair, front) = &mut meshes[at].1;
                if let Some((mesh, _)) = publish_mesh_pair(pair, front, vertices, indices) {
                    renderer.mesh = mesh;
                    // A signed-distance brick is baked per mesh key: never for one that rewrites.
                    renderer.gi_proxy = false;
                }
            }
        }
        state.sections = meshes;
    }
}
