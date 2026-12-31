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

    fn kib_grid_glb(side: usize) -> Vec<u8> {
        let mut positions = Vec::with_capacity((side + 1) * (side + 1));
        let mut normals = Vec::with_capacity((side + 1) * (side + 1));
        let mut uvs = Vec::with_capacity((side + 1) * (side + 1));
        for y in 0..=side {
            for x in 0..=side {
                let fx = x as f32 / side as f32;
                let fy = y as f32 / side as f32;
                let z = (fx * std::f32::consts::PI).sin() * (fy * std::f32::consts::PI).sin() * 0.25;
                positions.push([fx * 4.0, fy * 4.0, z]);
                normals.push([0.0f32, 0.0, 1.0]);
                uvs.push([fx, fy]);
            }
        }
        let mut indices = Vec::with_capacity(side * side * 6);
        let stride = (side + 1) as u16;
        for y in 0..side as u16 {
            for x in 0..side as u16 {
                let i = y * stride + x;
                indices.extend_from_slice(&[i, i + 1, i + stride + 1, i, i + stride + 1, i + stride]);
            }
        }
        let mut bin = Vec::new();
        let mut views = Vec::new();
        let mut push = |bytes: Vec<u8>, bin: &mut Vec<u8>| {
            let offset = bin.len();
            bin.extend_from_slice(&bytes);
            while !bin.len().is_multiple_of(4) {
                bin.push(0);
            }
            views.push(serde_json::json!({ "buffer": 0, "byteOffset": offset, "byteLength": bytes.len() }));
            views.len() - 1
        };
        let p_view = push(
            positions.iter().flatten().flat_map(|v| v.to_le_bytes()).collect(),
            &mut bin,
        );
        let n_view = push(
            normals.iter().flatten().flat_map(|v| v.to_le_bytes()).collect(),
            &mut bin,
        );
        let u_view = push(
            uvs.iter().flatten().flat_map(|v| v.to_le_bytes()).collect(),
            &mut bin,
        );
        let i_view = push(indices.iter().flat_map(|i| i.to_le_bytes()).collect(), &mut bin);
        let doc = serde_json::json!({
            "asset": { "version": "2.0" },
            "scene": 0,
            "scenes": [{ "nodes": [0] }],
            "nodes": [{ "name": "Grid", "mesh": 0 }],
            "meshes": [{ "primitives": [{ "attributes": { "POSITION": 0, "NORMAL": 1, "TEXCOORD_0": 2 }, "indices": 3 }] }],
            "buffers": [{ "byteLength": bin.len() }],
            "bufferViews": views,
            "accessors": [
                { "bufferView": p_view, "componentType": 5126, "count": positions.len(), "type": "VEC3", "min": [0.0, 0.0, 0.0], "max": [4.0, 4.0, 0.25] },
                { "bufferView": n_view, "componentType": 5126, "count": normals.len(), "type": "VEC3" },
                { "bufferView": u_view, "componentType": 5126, "count": uvs.len(), "type": "VEC2" },
                { "bufferView": i_view, "componentType": 5123, "count": indices.len(), "type": "SCALAR" }
            ]
        });
        let mut text = serde_json::to_vec(&doc).expect("json");
        while !text.len().is_multiple_of(4) {
            text.push(b' ');
        }
        let total = 12 + 8 + text.len() + 8 + bin.len();
        let mut glb = Vec::with_capacity(total);
        glb.extend_from_slice(b"glTF");
        glb.extend_from_slice(&2u32.to_le_bytes());
        glb.extend_from_slice(&(total as u32).to_le_bytes());
        glb.extend_from_slice(&(text.len() as u32).to_le_bytes());
        glb.extend_from_slice(b"JSON");
        glb.extend_from_slice(&text);
        glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
        glb.extend_from_slice(b"BIN\0");
        glb.extend_from_slice(&bin);
        glb
    }

    fn kib_single_triangle_glb() -> Vec<u8> {
        let positions: [f32; 9] = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0];
        let bin: Vec<u8> = positions.iter().flat_map(|v| v.to_le_bytes()).collect();
        let doc = serde_json::json!({
            "asset": { "version": "2.0" },
            "scene": 0,
            "scenes": [{ "nodes": [0] }],
            "nodes": [{ "name": "Tri", "mesh": 0 }],
            "meshes": [{ "primitives": [{ "attributes": { "POSITION": 0 } }] }],
            "buffers": [{ "byteLength": bin.len() }],
            "bufferViews": [{ "buffer": 0, "byteOffset": 0, "byteLength": bin.len() }],
            "accessors": [{
                "bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3",
                "min": [0.0, 0.0, 0.0], "max": [1.0, 1.0, 0.0]
            }]
        });
        let mut text = serde_json::to_vec(&doc).expect("json");
        while !text.len().is_multiple_of(4) {
            text.push(b' ');
        }
        let total = 12 + 8 + text.len() + 8 + bin.len();
        let mut glb = Vec::with_capacity(total);
        glb.extend_from_slice(b"glTF");
        glb.extend_from_slice(&2u32.to_le_bytes());
        glb.extend_from_slice(&(total as u32).to_le_bytes());
        glb.extend_from_slice(&(text.len() as u32).to_le_bytes());
        glb.extend_from_slice(b"JSON");
        glb.extend_from_slice(&text);
        glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
        glb.extend_from_slice(b"BIN\0");
        glb.extend_from_slice(&bin);
        glb
    }

    /// Level models imported from glTF through `MeshSource` and `spawn_gltf_hierarchy` attach
    /// `MeshLodChain` when the mesh simplifies so forced-LOD controls switch triangle count and
    /// LOD coloring; unsimplifiable single-triangle meshes and lightmap receivers keep no chain.
    #[test]
    fn kib_model_loader_consumers_imported_gltf_level_model_forced_lod() {
        let root = regia_test_utils::unique_temp_dir("kib-gltf-lod");
        std::fs::create_dir_all(root.join("assets")).expect("assets");
        let grid_path = root.join("assets/grid.glb");
        let tri_path = root.join("assets/tri.glb");
        std::fs::write(&grid_path, kib_grid_glb(8)).expect("grid glb");
        std::fs::write(&tri_path, kib_single_triangle_glb()).expect("tri glb");

        let mut world = World::new();
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        let grid_owner = world
            .spawn((
                regia_render::MeshSource::new("assets/grid.glb", ""),
                Transform::default(),
            ))
            .id();
        let tri_owner = world
            .spawn((
                regia_render::MeshSource::new("assets/tri.glb", ""),
                Transform::default(),
            ))
            .id();
        let receiver_owner = world
            .spawn((
                regia_render::MeshSource::new("assets/grid.glb", ""),
                regia_render::lightmap::LightmapReceiver {
                    entry: "baked_grid".into(),
                },
                Transform::default(),
            ))
            .id();

        crate::mesh_source::resolve_mesh_sources(&mut world);

        let grid_part = world
            .get::<crate::mesh_source::ResolvedMesh>(grid_owner)
            .expect("resolved grid")
            .parts[0];
        let tri_part = world
            .get::<crate::mesh_source::ResolvedMesh>(tri_owner)
            .expect("resolved tri")
            .parts[0];
        let receiver_part = world
            .get::<crate::mesh_source::ResolvedMesh>(receiver_owner)
            .expect("resolved receiver")
            .parts[0];

        let chain = world
            .get::<MeshLodChain>(grid_part)
            .expect("imported glTF MeshSource part must carry MeshLodChain")
            .clone();
        assert!(
            chain.levels.len() >= 2,
            "grid simplifies to at least 2 LOD levels: {}",
            chain.levels.len()
        );
        assert!(
            chain.levels[1].indices.len() < chain.levels[0].indices.len(),
            "LOD 1 must have fewer indices than LOD 0"
        );
        assert!(
            world.get::<MeshLodChain>(tri_part).is_none(),
            "a 1-triangle mesh cannot simplify and must not attach a 1-level chain"
        );
        assert!(
            world.get::<MeshLodChain>(receiver_part).is_none(),
            "a LightmapReceiver entity must not attach MeshLodChain"
        );

        let mut meshes = crate::render::extract(&mut world).meshes;
        let find =
            |meshes: &[ExtractedMesh], e| meshes.iter().find(|m| m.entity == e).cloned().expect("extracted");
        assert_eq!(apply_pane_lod(&world, &mut meshes, PaneLod::Auto), 0);
        assert_eq!(lod_color(&find(&meshes, grid_part)), LOD_COLORS[0]);

        assert_eq!(apply_pane_lod(&world, &mut meshes, PaneLod::Fixed(1)), 1);
        let forced = find(&meshes, grid_part);
        assert_eq!(forced.lod_key, mesh_lod_cache_key(1, false));
        assert_eq!(
            forced.draw_indices.as_deref().map(Vec::len),
            Some(chain.levels[1].indices.len())
        );
        assert_eq!(lod_color(&forced), LOD_COLORS[1]);
        assert!(find(&meshes, tri_part).draw_indices.is_none());

        let last = chain.levels.len() - 1;
        assert_eq!(apply_pane_lod(&world, &mut meshes, PaneLod::Fixed(7)), 1);
        let clamped = find(&meshes, grid_part);
        assert_eq!(clamped.lod_key, mesh_lod_cache_key(last, false));
        assert_eq!(lod_color(&clamped), LOD_COLORS[last]);

        // Hierarchy spawn also attaches MeshLodChain to simplifying glTF nodes.
        let spawned = crate::gltf_hierarchy::spawn_gltf_hierarchy(
            &mut world,
            &grid_path,
            &crate::gltf_hierarchy::GltfSpawnOptions::default(),
        )
        .expect("spawn hierarchy");
        let node_entity = spawned.entity("Grid").expect("Grid node");
        let node_chain = world
            .get::<MeshLodChain>(node_entity)
            .expect("spawned glTF hierarchy node must carry MeshLodChain");
        assert!(node_chain.levels.len() >= 2);
        let _ = std::fs::remove_dir_all(&root);
    }
}
