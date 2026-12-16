// SPDX-License-Identifier: MPL-2.0
//! A viewport pane's forced level of detail ([`crate::views::PaneLod`], View ▸ Level of detail,
//! `editor.set_viewport { lod }`).
//!
//! With [`PaneLod::Fixed`], every extracted draw of an entity with a
//! [`regia_render::MeshLodChain`] of two or more levels draws that level's triangles (clamped to
//! the chain's last level), with the level's draw key, so the LOD coloring view
//! ([`regia_render::debug_shading`]) colors it as that level and the mesh cache keeps one index
//! buffer per level. Picking still tests the full mesh. [`PaneLod::Auto`] leaves the extraction
//! as it is (the editor panes draw full detail). The pane's badge warns while a level
//! is forced ([`crate::viewport_badges`]).

use regia_ecs::prelude::World;
use regia_render::runtime::ExtractedMesh;
use regia_render::{MeshLodChain, mesh_lod_cache_key};
use std::sync::Arc;

use crate::views::PaneLod;

/// Draws `meshes` at the pane's forced level of detail `lod`. Returns how many draws were set to
/// a level (0 for [`PaneLod::Auto`], or when no drawn entity has a chain). A draw keeps its
/// shadow setting, so its shadow comes from the same level.
pub fn apply_pane_lod(world: &World, meshes: &mut [ExtractedMesh], lod: PaneLod) -> usize {
    if lod == PaneLod::Auto {
        return 0;
    }
    let _span = tracing::trace_span!(target: "regia_editor", "pane_lod", meshes = meshes.len()).entered();
    let mut forced = 0;
    for mesh in meshes {
        let Some(chain) = world
            .get_entity(mesh.entity)
            .ok()
            .and_then(|e| e.get::<MeshLodChain>())
        else {
            continue;
        };
        let Some(level) = lod.level_for(chain.levels.len()) else {
            continue;
        };
        mesh.draw_indices = Some(Arc::clone(&chain.levels[level].indices));
        mesh.lod_key = mesh_lod_cache_key(level, false);
        mesh.lod_dither = 0.0;
        forced += 1;
    }
    forced
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_render::debug_shading::{LOD_COLORS, debug_shading_meshes};
    use regia_render::{CpuMesh, DebugViewMode, LabMaterial, LabVertex, MeshLodLevel, MeshRenderer};
    use regia_scene::{GlobalTransform, Transform};

    fn triangle_mesh() -> Arc<CpuMesh> {
        let v = |p: [f32; 3]| LabVertex::from_pos_normal_uv(p, [0.0, 0.0, 1.0], [0.0, 0.0]);
        Arc::new(CpuMesh {
            vertices: vec![v([0.0, 0.0, 0.0]), v([1.0, 0.0, 0.0]), v([0.0, 1.0, 0.0])],
            indices: vec![0, 1, 2, 0, 2, 1],
        })
    }

    fn chain(levels: usize) -> MeshLodChain {
        MeshLodChain {
            levels: (0..levels)
                .map(|level| MeshLodLevel {
                    // Level n keeps fewer triangles than level n - 1.
                    indices: Arc::new(if level == 0 {
                        vec![0, 1, 2, 0, 2, 1]
                    } else {
                        vec![0, 1, 2]
                    }),
                    screen_size: 1.0 / (level as f32 + 1.0),
                })
                .collect(),
            bounds_center: [0.0; 3],
            bounds_radius: 1.0,
        }
    }

    fn spawn(world: &mut World, chain: Option<MeshLodChain>) -> regia_ecs::prelude::Entity {
        let transform = Transform::default();
        let mut entity = world.spawn((
            MeshRenderer::new(triangle_mesh(), Arc::new(LabMaterial::default())),
            transform,
            GlobalTransform(transform.compute_affine()),
        ));
        if let Some(chain) = chain {
            entity.insert(chain);
        }
        entity.id()
    }

    fn lod_color(mesh: &ExtractedMesh) -> [f32; 3] {
        let colored =
            debug_shading_meshes(std::slice::from_ref(mesh), DebugViewMode::LodColor).expect("handled");
        let [r, g, b, _] = colored[0].material.base_color;
        [r, g, b]
    }

    /// VPD-10: a fixed pane level draws every chained mesh at that level (clamped to its chain),
    /// the LOD coloring view shows the forced level, unchained meshes and the automatic setting
    /// leave the extraction unchanged.
    #[test]
    fn forced_pane_lod_draws_the_level_and_lod_color_shows_it() {
        let mut world = World::new();
        let three = spawn(&mut world, Some(chain(3)));
        let two = spawn(&mut world, Some(chain(2)));
        let plain = spawn(&mut world, None);
        let mut meshes = crate::render::extract(&mut world).meshes;
        assert_eq!(meshes.len(), 3, "every renderer extracts");
        let of = |meshes: &[ExtractedMesh], entity| {
            meshes
                .iter()
                .find(|m| m.entity == entity)
                .cloned()
                .expect("extracted")
        };
        for mesh in &meshes {
            assert_eq!(
                lod_color(mesh),
                LOD_COLORS[0],
                "automatic: the extraction's level"
            );
        }
        let before = meshes.iter().map(|m| m.lod_key).collect::<Vec<_>>();
        assert_eq!(apply_pane_lod(&world, &mut meshes, PaneLod::Auto), 0);
        assert_eq!(meshes.iter().map(|m| m.lod_key).collect::<Vec<_>>(), before);

        assert_eq!(apply_pane_lod(&world, &mut meshes, PaneLod::Fixed(2)), 2);
        let forced = of(&meshes, three);
        assert_eq!(forced.lod_key, mesh_lod_cache_key(2, false));
        assert_eq!(forced.draw_indices.as_deref().map(Vec::len), Some(3));
        assert_eq!(
            lod_color(&forced),
            LOD_COLORS[2],
            "the LOD coloring view shows level 2"
        );
        let clamped = of(&meshes, two);
        assert_eq!(
            clamped.lod_key,
            mesh_lod_cache_key(1, false),
            "clamped to the last level"
        );
        assert_eq!(lod_color(&clamped), LOD_COLORS[1]);
        let untouched = of(&meshes, plain);
        assert!(untouched.draw_indices.is_none() && untouched.lod_key == 0);

        assert_eq!(apply_pane_lod(&world, &mut meshes, PaneLod::Fixed(0)), 2);
        assert_eq!(lod_color(&of(&meshes, three)), LOD_COLORS[0]);
    }
}
