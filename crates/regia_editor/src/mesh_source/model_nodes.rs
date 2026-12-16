// SPDX-License-Identifier: MPL-2.0
//! The per-node view of a glTF/GLB ([`load_gltf_model_nodes`]): the merged loader's geometry kept
//! per source node instead of merged per material, with each node's identity (glTF node index,
//! index path from the scene root, parent, children, local and world transforms). A tool builds a
//! part tree from it without a `World` and without rewriting the file; [`LoadedModelNodes::assemble`]
//! gives back exactly what [`super::load_gltf_model_with_options`] returns.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;

use regia_core::math::{Mat4, Vec3};
use regia_render::{CpuMaterial, CpuMesh, LabVertex};

use super::{
    GltfLoadOptions, GltfSource, LoadedMapReport, LoadedModel, ModelPart, PartMaterials, bake_primitive_copy,
    collision_part,
};

/// What a source node is, from its name and mesh (the hierarchy spawn uses the same rules).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModelNodeKind {
    /// A node with a mesh.
    Mesh,
    /// A `collision_*` node ([`regia_asset::is_collision_node_name`]), with or without a mesh. Its
    /// mesh is baked only with [`GltfLoadOptions::keep_collision_nodes`] (ADR-1622).
    Collision,
    /// A node without a mesh whose name starts with `socket_`: an attachment point.
    Socket,
    /// Any other node without a mesh: a transform in the hierarchy.
    Empty,
}

impl ModelNodeKind {
    /// Lowercase name (`mesh`, `collision`, `socket`, `empty`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mesh => "mesh",
            Self::Collision => "collision",
            Self::Socket => "socket",
            Self::Empty => "empty",
        }
    }
}

/// One baked part of a node: the geometry of the node's primitives that use one material.
#[derive(Debug, Clone)]
pub struct ModelNodePart {
    /// The glTF material index of these primitives (`None`: no material). Collision parts are
    /// always `None`; they use the default material.
    pub material_index: Option<usize>,
    /// The mesh (model space: the node's world transform is baked in) and its material, shared
    /// with every other part that uses the same glTF material.
    pub part: ModelPart,
}

/// One node of the default scene with its source identity and its own geometry.
#[derive(Debug, Clone)]
pub struct LoadedModelNode {
    /// The glTF node index: the stable key. Names are not unique and may be missing.
    pub index: usize,
    /// The authored name (`None` for an unnamed node).
    pub name: Option<String>,
    /// The authored name, or `node_<index>` when it is missing or empty (the hierarchy spawn's
    /// rule).
    pub display_name: String,
    /// Node indices from the scene root down to this node (inclusive): unique, like `index`.
    pub index_path: Vec<usize>,
    /// Display names from the scene root down, joined with `/`: for people, not unique.
    pub name_path: String,
    /// The parent node index (`None` for a scene root).
    pub parent: Option<usize>,
    /// The child node indices, in authored order.
    pub children: Vec<usize>,
    /// The node's own transform.
    pub local: Mat4,
    /// The transform from node space to model space (parents composed in).
    pub world: Mat4,
    /// What the node is.
    pub kind: ModelNodeKind,
    /// The glTF mesh index, when the node has a mesh.
    pub mesh: Option<usize>,
    /// The node has a mesh that was not baked: the visible-node filter rejected it (an unwanted
    /// LOD level, say), or it is a collision hull and the collision layer was not asked for.
    pub filtered: bool,
    /// The node's geometry, one part per glTF material in material-index order (no material
    /// first); empty for nodes without a baked mesh.
    pub parts: Vec<ModelNodePart>,
    /// Model-space bounds of the node's geometry (`None` without geometry).
    pub aabb: Option<(Vec3, Vec3)>,
}

impl LoadedModelNode {
    /// Triangles across the node's parts.
    #[must_use]
    pub fn triangles(&self) -> usize {
        self.parts.iter().map(|p| p.part.mesh.indices.len() / 3).sum()
    }

    /// Vertices across the node's parts.
    #[must_use]
    pub fn vertices(&self) -> usize {
        self.parts.iter().map(|p| p.part.mesh.vertices.len()).sum()
    }

    /// Steps from the scene root (0 for a root).
    #[must_use]
    pub fn depth(&self) -> usize {
        self.index_path.len().saturating_sub(1)
    }

    /// The node's world transform mirrors (negative determinant): its baked winding was flipped
    /// back so faces still point out.
    #[must_use]
    pub fn mirrored(&self) -> bool {
        self.world.determinant() < 0.0
    }
}

/// Every node of a glTF/GLB's default scene with its own baked geometry ([`load_gltf_model_nodes`]).
#[derive(Debug, Clone)]
pub struct LoadedModelNodes {
    /// The nodes in bake order: depth first, last scene root first, a node's children from the
    /// last. This is the merged loader's order, so concatenating parts in it reproduces the
    /// merged buffers. Use [`Self::node`] to look a node up by glTF index.
    pub nodes: Vec<LoadedModelNode>,
    /// The scene's root node indices, in authored order.
    pub roots: Vec<usize>,
    /// Model-space bounds, as [`LoadedModel::aabb_min`]: over visible parts, or over the
    /// collision layer when nothing visible is left; zero without geometry.
    pub aabb_min: Vec3,
    /// See [`Self::aabb_min`].
    pub aabb_max: Vec3,
    by_index: HashMap<usize, usize>,
    loaded_maps: Vec<LoadedMapReport>,
}

/// One material group while merging: its vertices, its indices, and the first part seen for that
/// material (which supplies the shared material payload and the part name).
type MergeGroup = (Vec<LabVertex>, Vec<u32>, Option<ModelPart>);

impl LoadedModelNodes {
    /// The node with glTF index `index`, when it is in the default scene.
    #[must_use]
    pub fn node(&self, index: usize) -> Option<&LoadedModelNode> {
        self.by_index.get(&index).and_then(|&i| self.nodes.get(i))
    }

    /// Loader-side texture binding report for every glTF material slot (`base_color`, `normal`,
    /// `orm`, `occlusion`, `emissive`), reflecting what actually decoded and bound on the runtime
    /// materials used by visible parts.
    #[must_use]
    pub fn loaded_maps(&self) -> &[LoadedMapReport] {
        &self.loaded_maps
    }

    /// Every node whose display name is `name` (several when names repeat).
    pub fn nodes_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a LoadedModelNode> + 'a {
        self.nodes.iter().filter(move |n| n.display_name == name)
    }

    /// The socket nodes ([`ModelNodeKind::Socket`]).
    pub fn sockets(&self) -> impl Iterator<Item = &LoadedModelNode> + '_ {
        self.nodes.iter().filter(|n| n.kind == ModelNodeKind::Socket)
    }

    /// `index` and every node under it, in bake order (empty when `index` is not in the scene).
    pub fn subtree(&self, index: usize) -> impl Iterator<Item = &LoadedModelNode> + '_ {
        self.nodes.iter().filter(move |n| n.index_path.contains(&index))
    }

    /// Visible triangles (collision nodes not counted), as [`LoadedModel::triangles`].
    #[must_use]
    pub fn triangles(&self) -> usize {
        self.nodes
            .iter()
            .filter(|n| n.kind != ModelNodeKind::Collision)
            .map(LoadedModelNode::triangles)
            .sum()
    }

    /// Triangles of the retained collision layer.
    #[must_use]
    pub fn collision_triangles(&self) -> usize {
        self.nodes
            .iter()
            .filter(|n| n.kind == ModelNodeKind::Collision)
            .map(LoadedModelNode::triangles)
            .sum()
    }

    /// Merges the nodes back into one part per material plus one collision part: the same
    /// vertices, indices, part order, names and bounds as [`super::load_gltf_model_with_options`]
    /// with the same filter and options. Parts share the nodes' material payloads.
    #[must_use]
    pub fn assemble(&self) -> LoadedModel {
        let mut groups: BTreeMap<Option<usize>, MergeGroup> = BTreeMap::new();
        let mut collision: (Vec<LabVertex>, Vec<u32>) = (Vec::new(), Vec::new());
        let mut collision_material = None;
        for node in &self.nodes {
            for part in &node.parts {
                let (vertices, indices) = if node.kind == ModelNodeKind::Collision {
                    collision_material.get_or_insert_with(|| Arc::clone(&part.part.material));
                    (&mut collision.0, &mut collision.1)
                } else {
                    let group = groups.entry(part.material_index).or_default();
                    group.2.get_or_insert_with(|| part.part.clone());
                    (&mut group.0, &mut group.1)
                };
                let base = vertices.len() as u32;
                vertices.extend_from_slice(&part.part.mesh.vertices);
                indices.extend(part.part.mesh.indices.iter().map(|i| base + i));
            }
        }
        let parts = groups
            .into_values()
            .filter_map(|(vertices, indices, first)| {
                let first = first?;
                (!indices.is_empty()).then(|| ModelPart {
                    mesh: Arc::new(CpuMesh { vertices, indices }),
                    material: first.material,
                    material_name: first.material_name,
                })
            })
            .collect();
        let mut collision_parts = Vec::new();
        if let Some(material) = collision_material.filter(|_| !collision.1.is_empty()) {
            collision_parts.push(collision_part(collision.0, collision.1, &material));
        }
        LoadedModel::from_parts(parts, collision_parts)
    }
}

/// Model-space bounds of some parts' vertices.
fn parts_bounds<'a>(parts: impl IntoIterator<Item = &'a ModelPart>) -> Option<(Vec3, Vec3)> {
    let mut bounds: Option<(Vec3, Vec3)> = None;
    for part in parts {
        for vertex in &part.mesh.vertices {
            let p = Vec3::from_array(vertex.position);
            bounds = Some(bounds.map_or((p, p), |(min, max)| (min.min(p), max.max(p))));
        }
    }
    bounds
}

/// Loads a glTF/GLB's default scene node by node: each node keeps its source identity and its own
/// geometry, baked to model space exactly as [`super::load_gltf_model_with_options`] bakes it
/// (same filter and [`GltfLoadOptions`] rules, same vertex attributes, mirrored winding flipped
/// back, `EXT_mesh_gpu_instancing` copies baked into the instancing node). Every scene node is
/// listed, including empty transforms, sockets, collision nodes and nodes the filter left out
/// ([`LoadedModelNode::filtered`]). Materials are built once per glTF material and shared by every
/// node that uses them. No `World` is involved.
///
/// ```no_run
/// use std::path::Path;
/// use std::sync::Arc;
/// use regia_editor::mesh_source::{GltfLoadOptions, load_gltf_model_nodes};
/// use regia_render::CpuMaterial;
///
/// let default_material = Arc::new(CpuMaterial::default());
/// let view = load_gltf_model_nodes(
///     Path::new("assets/vehicle.glb"),
///     &default_material,
///     &|name| regia_asset_pipeline::parse_lod_name(name).is_none_or(|(_, level)| level == 0),
///     GltfLoadOptions::default(),
/// )?;
/// for node in &view.nodes {
///     println!(
///         "{} {:?} parent {:?}: {} triangles in {} parts",
///         node.index, node.name, node.parent, node.triangles(), node.parts.len()
///     );
/// }
/// // Same geometry and bounds as `load_gltf_model_with_options` with this filter.
/// let merged = view.assemble();
/// # let _ = merged;
/// # Ok::<(), String>(())
/// ```
///
/// # Errors
///
/// The merged loader's errors, word for word: not a readable glTF (including hostile URIs, a
/// hostile GLB header and a node graph that is not a tree), no scene, or no triangles left in
/// either visible or retained collision geometry.
pub fn load_gltf_model_nodes(
    path: &Path,
    default_material: &Arc<CpuMaterial>,
    keep_mesh_node: &dyn Fn(&str) -> bool,
    options: GltfLoadOptions,
) -> Result<LoadedModelNodes, String> {
    let source = GltfSource::open(path)?;
    let mut materials = PartMaterials::new(&source, default_material);
    let mut nodes: Vec<LoadedModelNode> = Vec::new();
    let mut by_index: HashMap<usize, usize> = HashMap::new();
    source.walk(keep_mesh_node, options, |visit| {
        let node = &visit.node;
        let index = node.index();
        let name = node.name().map(str::to_string);
        let display_name = name
            .clone()
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| format!("node_{index}"));
        let parent_node = visit
            .parent
            .and_then(|p| by_index.get(&p))
            .and_then(|&i| nodes.get(i));
        let (mut index_path, name_path) = match parent_node {
            Some(parent) => (
                parent.index_path.clone(),
                format!("{}/{display_name}", parent.name_path),
            ),
            None => (Vec::new(), display_name.clone()),
        };
        index_path.push(index);
        let kind = if visit.is_collision {
            ModelNodeKind::Collision
        } else if node.mesh().is_some() {
            ModelNodeKind::Mesh
        } else if name.as_deref().is_some_and(|n| n.starts_with("socket_")) {
            ModelNodeKind::Socket
        } else {
            ModelNodeKind::Empty
        };
        let mut parts = Vec::new();
        if visit.kept {
            let mut groups: BTreeMap<Option<usize>, (Vec<LabVertex>, Vec<u32>)> = BTreeMap::new();
            source.bake_node(visit, |material, data, world| {
                let key = if visit.is_collision { None } else { material };
                let (vertices, indices) = groups.entry(key).or_default();
                bake_primitive_copy(world, data, vertices, indices);
            });
            for (material_index, (vertices, indices)) in groups {
                if indices.is_empty() {
                    continue;
                }
                let part = if visit.is_collision {
                    collision_part(vertices, indices, default_material)
                } else {
                    let (material, material_name) = materials.get(material_index);
                    ModelPart {
                        mesh: Arc::new(CpuMesh { vertices, indices }),
                        material,
                        material_name,
                    }
                };
                parts.push(ModelNodePart { material_index, part });
            }
        }
        let aabb = parts_bounds(parts.iter().map(|p| &p.part));
        by_index.insert(index, nodes.len());
        nodes.push(LoadedModelNode {
            index,
            name,
            display_name,
            index_path,
            name_path,
            parent: visit.parent,
            children: node.children().map(|c| c.index()).collect(),
            local: visit.local,
            world: visit.world,
            kind,
            mesh: node.mesh().map(|m| m.index()),
            filtered: node.mesh().is_some() && !visit.kept,
            parts,
            aabb,
        });
    })?;

    let visible = parts_bounds(
        nodes
            .iter()
            .filter(|n| n.kind != ModelNodeKind::Collision)
            .flat_map(|n| n.parts.iter().map(|p| &p.part)),
    );
    let collision = parts_bounds(
        nodes
            .iter()
            .filter(|n| n.kind == ModelNodeKind::Collision)
            .flat_map(|n| n.parts.iter().map(|p| &p.part)),
    );
    let Some((aabb_min, aabb_max)) = visible.or(collision) else {
        return Err(source.no_triangles());
    };
    let roots = source
        .opened
        .document
        .default_scene()
        .or_else(|| source.opened.document.scenes().next())
        .map(|scene| scene.nodes().map(|n| n.index()).collect())
        .unwrap_or_default();
    let loaded_maps = materials.loaded_maps();
    Ok(LoadedModelNodes {
        nodes,
        roots,
        aabb_min,
        aabb_max,
        by_index,
        loaded_maps,
    })
}
