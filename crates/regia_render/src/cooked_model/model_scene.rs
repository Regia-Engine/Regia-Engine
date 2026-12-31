// SPDX-License-Identifier: MPL-2.0
//! A cooked model as shared, spawnable data: the node hierarchy and one draw per part.
//!
//! [`load_model_scene`] reads a model through a [`PayloadReader`] on any thread and returns
//! [`ModelScene`], whose meshes, materials, LOD chains and morph targets sit behind `Arc`s: every
//! instance spawned from one [`ModelScene`] draws the same GPU meshes and textures. The spawner
//! itself (entities, skins, animations, events) is `regia_framework::model_spawn`.
//!
//! The naming and rotation rules the editor's glTF spawner shares are here too
//! ([`node_rotation`], [`node_entity_name`], [`part_entity_name`], [`instance_entity_name`],
//! [`is_socket_node`]).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use regia_core::glam::{Mat4, Quat, Vec4};
use regia_scene::Transform;

use super::all_lods::transform_to_node_space;
use super::*;
use crate::{CpuMaterial, MeshLodChain, MeshRenderer, MorphTargets};

/// Normalizes a glTF node rotation; a zero-length, non-finite or too-short-to-normalize
/// quaternion becomes identity.
#[must_use]
pub fn node_rotation(rotation: [f32; 4]) -> Quat {
    Vec4::from_array(rotation)
        .try_normalize()
        .map_or(Quat::IDENTITY, Quat::from_vec4)
}

/// The entity name of node `index`: the node's own name, or `node_<index>` when it has none.
#[must_use]
pub fn node_entity_name(name: Option<&str>, index: usize) -> String {
    name.filter(|n| !n.is_empty())
        .map_or_else(|| format!("node_{index}"), str::to_string)
}

/// The entity name of a draw that does not sit on its node's own entity: `<node>#<material>`.
#[must_use]
pub fn part_entity_name(node: &str, material: &str) -> String {
    format!("{node}#{material}")
}

/// The entity name of instance `index` of an instanced node: `<node>#instance_<index>`.
#[must_use]
pub fn instance_entity_name(node: &str, index: usize) -> String {
    format!("{node}#instance_{index}")
}

/// `true` for an attachment node: an empty node named `socket_*`.
#[must_use]
pub fn is_socket_node(name: &str, has_mesh: bool) -> bool {
    !has_mesh && name.starts_with("socket_")
}

/// One node of a [`ModelScene`], in the cooked node table's order.
#[derive(Clone, Debug)]
pub struct ModelSceneNode {
    /// The cooked node name (`Unnamed` when the source node has none).
    pub name: String,
    /// Transform relative to the parent node, or to the model for a scene root. A scene root's
    /// includes the importer's axis turn and scale.
    pub transform: Transform,
    /// Index of the parent in [`ModelScene::nodes`]; `None` for a scene root.
    pub parent: Option<usize>,
    /// Collision geometry ([`regia_asset::is_collision_node_name`]): never drawn.
    pub collision: bool,
}

/// One draw of a [`ModelScene`].
#[derive(Clone, Debug)]
pub struct ModelScenePart {
    /// The cooked node name of the part.
    pub node_name: String,
    /// The part's node in [`ModelScene::nodes`]; `None` in a model without a node table.
    pub node: Option<usize>,
    /// Whether [`Self::renderer`]'s vertices are in the node's space (draw on or under the node
    /// entity) or the model's (draw under the model root).
    pub space: CookedVertexSpace,
    /// The cooked mesh.
    pub mesh_id: AssetId,
    /// The cooked material, `None` for the default material.
    pub material_id: Option<AssetId>,
    /// LOD 0 and the material. Cloning it keeps the `Arc` identities the GPU upload cache keys on.
    pub renderer: MeshRenderer,
    /// Every generated LOD of the mesh; `None` for a mesh with one level.
    pub lods: Option<MeshLodChain>,
    /// Authored LOD level from the node name (`*_LOD<n>`), `0` otherwise.
    pub authored_lod: u32,
    /// A finer authored level of the same stem exists, so this one starts hidden: the model file
    /// carries no switch distances between authored levels.
    pub coarser_level: bool,
    /// Morph targets, packed for the morph pre-pass.
    pub morphs: Option<Arc<MorphTargets>>,
    /// The joint names of the part's skin, in the order its vertices index them. Empty for a
    /// rigid part.
    pub skin_joints: Arc<[String]>,
}

/// A loaded cooked model, ready to spawn any number of times.
#[derive(Clone, Debug, Default)]
pub struct ModelScene {
    /// The scene graph, parents before children. Empty for a cooked model version 1.
    pub nodes: Vec<ModelSceneNode>,
    /// Every part at every authored LOD.
    pub parts: Vec<ModelScenePart>,
}

/// Loads the cooked model of `gltf` through `reader`, on any thread, with every authored part and
/// generated LOD, vertex colors, skins and morph targets.
///
/// A rigid part's vertices are moved into its node's space, measured with the transforms in
/// [`ModelScene::nodes`]. A skinned part (glTF ignores a skinned node's own transform), a part
/// whose node has no usable inverse and a part of a version 1 model stay in model space.
///
/// Each payload read is appended to `loaded`; hand them to `AssetServer::note_external_load`.
///
/// # Errors
///
/// As [`load_cooked_models_all_lods_with`].
#[tracing::instrument(skip_all, fields(%gltf))]
pub fn load_model_scene(
    reader: &PayloadReader,
    gltf: AssetId,
    loaded: &mut Vec<(AssetId, AssetSource)>,
) -> Result<ModelScene, CookedModelLodsError> {
    let model =
        all_lods::load_cooked_model_all_lods_from(reader, gltf, CookedModelLodsOptions::lossless(), loaded)?;
    ModelScene::from_cooked(model)
}

impl ModelScene {
    /// Packs a model loaded in model space ([`CookedModelLodsOptions::node_local`] off).
    fn from_cooked(model: CookedModelLods) -> Result<Self, CookedModelLodsError> {
        let (nodes, worlds) = scene_nodes(&model.nodes);
        let materials: Vec<Arc<CpuMaterial>> = model.materials.into_iter().map(Arc::new).collect();
        let finest = finest_levels(&model.parts);
        let mut parts = Vec::with_capacity(model.parts.len());
        for mut part in model.parts {
            let world = part.node_index.and_then(|n| worlds.get(n).copied());
            let space = match world {
                Some(world)
                    if part.skin.is_none()
                        && transform_to_node_space(&mut part.vertices, &mut part.morph_targets, world) =>
                {
                    CookedVertexSpace::Node
                }
                _ => CookedVertexSpace::Model,
            };
            let morphs = part.morph_set().map_err(|source| CookedModelLodsError::Morphs {
                id: part.mesh_id,
                source,
            })?;
            let lods = part.lod_chain();
            let coarser_level = !finest.contains(&(lod_stem(&part.node), part.authored_lod));
            // The first level is the draw's own index list; the chain, when there is one, holds
            // the same levels again as separately shared lists.
            let indices = match part.lod_indices(0) {
                Some(lod0) if lod0.len() == part.indices.len() => std::mem::take(&mut part.indices),
                Some(lod0) => lod0.to_vec(),
                None => std::mem::take(&mut part.indices),
            };
            let material = materials.get(part.material).cloned().unwrap_or_default();
            parts.push(ModelScenePart {
                node: part.node_index,
                space,
                mesh_id: part.mesh_id,
                material_id: model.material_ids.get(part.material).copied().flatten(),
                renderer: MeshRenderer::new(
                    Arc::new(crate::CpuMesh {
                        vertices: part.vertices,
                        indices,
                    }),
                    material,
                ),
                lods,
                authored_lod: part.authored_lod,
                coarser_level,
                morphs,
                skin_joints: part
                    .skin
                    .map_or_else(|| Arc::from([]), |skin| Arc::from(skin.joint_names)),
                node_name: part.node,
            });
        }
        Ok(Self { nodes, parts })
    }
}

/// The spawnable nodes and each one's world matrix as the spawned transforms compose it. A glTF
/// matrix with shear has no translation/rotation/scale form, so the composed world, not the
/// cooked one, is what the vertices must be measured against.
fn scene_nodes(cooked: &[CookedModelLodNode]) -> (Vec<ModelSceneNode>, Vec<Mat4>) {
    let mut worlds: Vec<Mat4> = Vec::with_capacity(cooked.len());
    let mut nodes = Vec::with_capacity(cooked.len());
    for (index, node) in cooked.iter().enumerate() {
        let (scale, rotation, translation) = node.local.to_scale_rotation_translation();
        let transform = Transform {
            translation,
            rotation: node_rotation(rotation.to_array()),
            scale,
        };
        let local = Mat4::from_scale_rotation_translation(scale, transform.rotation, translation);
        // The cook writes parents first; anything else in the file is treated as a root.
        let parent = node.parent.filter(|&p| p < index);
        worlds.push(match parent.and_then(|p| worlds.get(p)) {
            Some(world) => *world * local,
            None => local,
        });
        nodes.push(ModelSceneNode {
            name: node.name.clone(),
            transform,
            parent,
            collision: regia_asset::is_collision_node_name(&node.name),
        });
    }
    (nodes, worlds)
}

/// The node name without its `_LOD<n>` suffix, lower case.
fn lod_stem(node: &str) -> String {
    let lower = node.to_ascii_lowercase();
    match lower.rfind("_lod") {
        Some(at) if lower[at + 4..].parse::<u32>().is_ok() => lower[..at].to_string(),
        _ => lower,
    }
}

/// The finest authored level present for each stem.
fn finest_levels(parts: &[CookedModelLodPart]) -> HashSet<(String, u32)> {
    let mut finest: HashMap<String, u32> = HashMap::new();
    for part in parts {
        let level = finest.entry(lod_stem(&part.node)).or_insert(part.authored_lod);
        *level = (*level).min(part.authored_lod);
    }
    finest.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use regia_core::glam::Vec3;

    use super::*;

    #[test]
    fn a_rotation_without_a_direction_becomes_identity() {
        assert_eq!(node_rotation([0.0; 4]), Quat::IDENTITY);
        assert_eq!(node_rotation([f32::NAN, 0.0, 0.0, 1.0]), Quat::IDENTITY);
        assert!((node_rotation([0.0, 2.0, 0.0, 0.0]).length() - 1.0).abs() < 1e-6);
    }

    #[test]
    fn entity_names_follow_the_node_the_material_and_the_instance() {
        assert_eq!(node_entity_name(Some("Hull"), 3), "Hull");
        assert_eq!(node_entity_name(Some(""), 3), "node_3");
        assert_eq!(node_entity_name(None, 0), "node_0");
        assert_eq!(part_entity_name("Hull", "Paint"), "Hull#Paint");
        assert_eq!(instance_entity_name("Tree", 2), "Tree#instance_2");
        assert!(is_socket_node("socket_muzzle", false));
        assert!(!is_socket_node("socket_muzzle", true));
    }

    #[test]
    fn a_stem_drops_only_a_numbered_lod_suffix() {
        assert_eq!(lod_stem("Hull_LOD1"), "hull");
        assert_eq!(lod_stem("Hull_lodge"), "hull_lodge");
        assert_eq!(lod_stem("Hull"), "hull");
    }

    /// A sheared node cannot be a `Transform`; the composed world is what its vertices use, and
    /// a parent listed after its child is not followed.
    #[test]
    fn worlds_compose_the_spawned_transforms() {
        let shear = Mat4::from_cols(
            Vec4::new(1.0, 0.0, 0.0, 0.0),
            Vec4::new(0.5, 1.0, 0.0, 0.0),
            Vec4::new(0.0, 0.0, 1.0, 0.0),
            Vec4::new(1.0, 2.0, 3.0, 1.0),
        );
        let node = |local, parent| CookedModelLodNode {
            name: "n".into(),
            local,
            world: local,
            parent,
        };
        let (nodes, worlds) = scene_nodes(&[
            node(shear, None),
            node(Mat4::from_translation(Vec3::X), Some(0)),
            node(Mat4::IDENTITY, Some(7)),
        ]);
        assert_eq!(nodes[2].parent, None);
        let root = Mat4::from_scale_rotation_translation(
            nodes[0].transform.scale,
            nodes[0].transform.rotation,
            nodes[0].transform.translation,
        );
        assert!(worlds[1].abs_diff_eq(root * Mat4::from_translation(Vec3::X), 1e-5));
    }
}
