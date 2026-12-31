// SPDX-License-Identifier: MPL-2.0
//! Opt-in authored and generated LOD loading (compact meshes get MikkTSpace tangents at load, ADR-8025).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use regia_asset::{CookedModelPart, GpuMeshLod};
use regia_core::glam::{Mat3, Mat4, Vec3};

use super::*;
use crate::{MaterialImage, SharedImage};

/// Every authored part of one cooked glTF, in cooked manifest order.
#[derive(Clone, Debug, Default)]
pub struct CookedModelLods {
    /// Parts, including authored LODs above zero. Node names need not be unique.
    pub parts: Vec<CookedModelLodPart>,
    /// Complete resolved material table across all parts, in first-use order.
    /// Images share residency across every model in the loader call.
    pub materials: Vec<LabMaterial>,
    /// Cooked identities parallel to [`Self::materials`]; `None` is the default material.
    pub material_ids: Vec<Option<AssetId>>,
    /// The cooked scene graph: every node the import walked, parents before children
    /// ([`CookedModelLodPart::node_index`] and [`CookedModelLodNode::parent`] index it). Empty
    /// for a model cooked before the node table existed (cooked model version 1).
    pub nodes: Vec<CookedModelLodNode>,
}

/// One node of a cooked model's scene graph.
///
/// Matrices are in the cooked frame: a scene root's `local` includes the importer's axis turn
/// and scale, so `world == nodes[parent].world * local` for a node with a parent and
/// `world == local` for a root.
#[derive(Clone, Debug, PartialEq)]
pub struct CookedModelLodNode {
    /// The glTF node's name (`Unnamed` when it has none).
    pub name: String,
    /// Transform relative to the parent node.
    pub local: Mat4,
    /// Transform relative to the model.
    pub world: Mat4,
    /// The parent's index in [`CookedModelLods::nodes`], `None` for a scene root.
    pub parent: Option<usize>,
}

/// Which space a [`CookedModelLodPart`]'s vertices (and morph deltas) are in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CookedVertexSpace {
    /// Model space: the cook baked the node's world transform into the vertices (a skinned part
    /// baked its skin's matrix). The part draws at the model's transform.
    #[default]
    Model,
    /// The part's node space: the load removed [`CookedModelLodPart::world`] from the vertices
    /// ([`CookedModelLodsOptions::node_local`]). The part draws at the model's transform times
    /// its node's world (or an animated version of it).
    Node,
}

/// One authored part, with a single vertex array and all generated index LODs.
#[derive(Clone, Debug)]
pub struct CookedModelLodPart {
    /// Exact cooked node name (for example `Hull_LOD1`). Unnamed or duplicate nodes keep
    /// the cook's names; use [`Self::mesh_id`] to distinguish their primitives.
    pub node: String,
    /// Stable cooked mesh sub-asset identity, including the primitive within the node.
    pub mesh_id: AssetId,
    /// Authored node LOD from the case-insensitive `_LOD<n>` suffix, otherwise zero.
    pub authored_lod: u32,
    /// Index into the enclosing [`CookedModelLods::materials`] table.
    pub material: usize,
    /// The part's node in [`CookedModelLods::nodes`]; `None` for a model cooked before the node
    /// table existed.
    pub node_index: Option<usize>,
    /// The node's transform relative to its parent ([`CookedModelLodNode::local`]); identity
    /// without a node.
    pub local: Mat4,
    /// The node's transform relative to the model ([`CookedModelLodNode::world`]); identity
    /// without a node. For a skinned part it is the node's place in the hierarchy, not the
    /// matrix its vertices were baked with.
    pub world: Mat4,
    /// The node's parent in [`CookedModelLods::nodes`], `None` for a scene root or without a node.
    pub parent: Option<usize>,
    /// Which space [`Self::vertices`] and the morph deltas are in.
    pub vertex_space: CookedVertexSpace,
    /// GPU-ready vertices, including tangents: copied from a GPU-ready cooked mesh, or built with
    /// MikkTSpace tangents from a compact one. Joint indices and weights are the four strongest
    /// influences when [`Self::skin`] is set (see [`crate::CpuMesh::from_cooked`]); otherwise
    /// they are zero. Vertex color is white unless the load set
    /// [`CookedModelLodsOptions::vertex_colors`]; then it is the cooked `COLOR_0` (white for a
    /// mesh cooked without one).
    pub vertices: Vec<LabVertex>,
    /// Complete generated index buffer; ranges in [`Self::index_lods`] address this array.
    pub indices: Vec<u32>,
    /// Generated index LOD ranges and cooked screen thresholds, independent of authored LOD.
    /// A mesh without a LOD table gets one range covering its complete index buffer.
    pub index_lods: Vec<GpuMeshLod>,
    /// Unpacked skin from the compact mesh or the GPU-ready v3 trailing block. `None` when the
    /// mesh has no skin. Both influence sets are kept. The host adds [`crate::SkinJoints`] (the
    /// joint palette) before drawing a part whose vertex weights are not all zero.
    pub skin: Option<regia_asset::CpuSkin>,
    /// Unpacked sparse morph targets (names, moved vertex indices and deltas) in cooked order,
    /// from the compact mesh or the GPU-ready v3 trailing block, each validated against
    /// [`Self::vertices`]. Empty unless the load set [`CookedModelLodsOptions::morph_targets`],
    /// and empty for a mesh without targets. [`Self::morph_set`] packs them for drawing.
    pub morph_targets: Vec<regia_asset::CpuMorphTarget>,
    /// Authored second UV set (`TEXCOORD_1`) from the compact mesh or GPU-ready v4 trailing block
    /// (empty when absent, ADR-16579).
    pub uv1: Vec<[f32; 2]>,
}

impl CookedModelLodPart {
    /// Select a generated index LOD. Returns `None` for an absent level or invalid range,
    /// including a range the caller edited after loading. Does not copy vertices or indices.
    #[must_use]
    pub fn lod_indices(&self, lod: usize) -> Option<&[u32]> {
        let range = self.index_lods.get(lod)?;
        let start = usize::try_from(range.first_index).ok()?;
        let end = start.checked_add(usize::try_from(range.index_count).ok()?)?;
        self.indices.get(start..end)
    }

    /// Copy a selected generated index LOD into a [`LabMesh`] with the part's material index.
    /// Vertex bytes are preserved, including joint indices and weights; no tangent generation
    /// occurs. The mesh's joint palette is empty. A part with non-zero weights needs that
    /// palette (or an entity [`crate::SkinJoints`]) before it is submitted: an empty palette
    /// with weights can skin from another draw. Returns `None` under the same conditions as
    /// [`Self::lod_indices`]. The host adds its material-table offset when combining models
    /// into a scene.
    #[must_use]
    pub fn lab_mesh(&self, lod: usize) -> Option<LabMesh> {
        let indices = self.lod_indices(lod)?;
        Some(LabMesh {
            vertices: self.vertices.clone(),
            indices: indices.to_vec(),
            material: self.material,
            ..LabMesh::unskinned()
        })
    }

    /// Pack [`Self::morph_targets`] against [`Self::vertices`] for the morph pre-pass
    /// ([`crate::MeshMorphTargets`] holds the result). `Ok(None)` when the part has no targets
    /// (including a load without [`CookedModelLodsOptions::morph_targets`]).
    ///
    /// # Errors
    ///
    /// As [`crate::MorphTargets::new`] (a target edited after loading to an out-of-range index).
    pub fn morph_set(&self) -> Result<Option<Arc<crate::MorphTargets>>, crate::MorphTargetsError> {
        if self.morph_targets.is_empty() {
            return Ok(None);
        }
        crate::MorphTargets::new(&self.vertices, &self.morph_targets).map(|set| Some(Arc::new(set)))
    }

    /// Build a [`crate::MeshLodChain`] from [`Self::index_lods`] when the part carries two or
    /// more valid generated levels. Returns `None` for a single-level mesh or an invalid edited
    /// range.
    #[must_use]
    pub fn lod_chain(&self) -> Option<crate::MeshLodChain> {
        if self.index_lods.len() < 2 {
            return None;
        }
        let mut levels = Vec::with_capacity(self.index_lods.len());
        for (index, lod) in self.index_lods.iter().enumerate() {
            let indices = self.lod_indices(index)?;
            levels.push(crate::MeshLodLevel {
                indices: Arc::new(indices.to_vec()),
                screen_size: lod.screen_relative_size,
            });
        }
        let (bounds_center, bounds_radius) = crate::mesh_lod::bounding_sphere_of_vertices(&self.vertices);
        Some(crate::MeshLodChain {
            levels,
            bounds_center,
            bounds_radius,
        })
    }
}

/// Streams [`load_cooked_models_all_lods_with`] keeps beyond the default cooked draw.
///
/// The default (every field `false`) is [`load_cooked_models_all_lods`]: white vertex color and
/// no morph targets, the draw `specs/13` § 8 defines for cooked meshes. Build one with
/// [`Self::lossless`] or `..Default::default()`, so a later field stays off for existing code.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CookedModelLodsOptions {
    /// Keep the cooked `COLOR_0` in [`LabVertex::color`] instead of writing white. The color
    /// comes from the GPU-ready vertex color slot or the compact `COLOR_0` stream as stored
    /// (unorm16 in the compact form); a mesh cooked without `COLOR_0` stays white. The forward
    /// shader multiplies this attribute into base color.
    pub vertex_colors: bool,
    /// Fill [`CookedModelLodPart::morph_targets`] from the cooked morph targets.
    pub morph_targets: bool,
    /// Give each rigid part with a node its vertices in node space
    /// ([`CookedVertexSpace::Node`]): positions by the inverse of [`CookedModelLodPart::world`],
    /// normals by its transpose, tangents by its inverse (sign kept), and morph deltas the same
    /// way. A skinned part, a part without a node and a part
    /// whose world has no inverse keep model space. Not part of [`Self::lossless`]: it changes
    /// where a part must be drawn.
    pub node_local: bool,
}

impl CookedModelLodsOptions {
    /// Every optional stream on: vertex colors and morph targets. Vertices stay in model space
    /// ([`Self::node_local`] off).
    #[must_use]
    pub const fn lossless() -> Self {
        Self {
            vertex_colors: true,
            morph_targets: true,
            node_local: false,
        }
    }
}

/// Errors from [`load_cooked_models_all_lods`], separate from the legacy loader's errors.
#[derive(Debug, thiserror::Error)]
pub enum CookedModelLodsError {
    /// A model, material or mesh failed to load or validate.
    #[error(transparent)]
    Load(#[from] CookedModelError),
    /// The manifest contains no drawable parts at any authored LOD.
    #[error("model {0} has no parts")]
    Empty(AssetId),
    /// The skin has more joints than one palette holds ([`crate::MAX_JOINTS_PER_SKIN`]).
    /// [`crate::CpuMesh::from_cooked`] refuses the same skin.
    #[error("mesh {id} skin has {joints} joints; the renderer draws at most {max} per skin")]
    TooManyJoints {
        /// The cooked mesh.
        id: AssetId,
        /// Joints in the skin.
        joints: usize,
        /// [`crate::MAX_JOINTS_PER_SKIN`].
        max: usize,
    },
    /// A part's morph targets do not pack for drawing.
    #[error("mesh {id} morph targets: {source}")]
    Morphs {
        /// The cooked mesh.
        id: AssetId,
        /// What is wrong with them.
        source: crate::MorphTargetsError,
    },
}

/// Load every authored part and generated index LOD of several cooked glTFs, in input order.
///
/// Material tables include every authored LOD's materials (distinct asset identities remain
/// distinct). Every referenced texture is decoded once across the call. Shared image handles
/// let a renderer upload each image once per color space across the batch; packed detail/aux
/// images also share between uses of the same material. Loading itself performs no GPU work.
/// Image overrides retain the full cooked mip chain and bypass automatic material streaming.
///
/// Both mesh forms load. A GPU-ready mesh (a desktop pak built with `REGIA_PAK_GPU_MESHES=1`)
/// is copied, tangents included. A compact mesh (the default cook, the loose dev cache and
/// every Android pak) goes through the legacy decode
/// once: MikkTSpace tangents over LOD 0 for the one shared vertex array, and the compact mesh's
/// own generated LOD table, exactly as [`gpu_mesh_from_cooked`] converts it offline. A skin
/// (compact streams, or the GPU-ready layout v3 trailing block) is unpacked onto
/// [`CookedModelLodPart::skin`] and onto each vertex as [`crate::CpuMesh::from_cooked`] does;
/// `COLOR_0` is not applied (white) and morph targets are not unpacked: use
/// [`load_cooked_models_all_lods_with`] to keep them. The host adds [`crate::SkinJoints`].
/// A batch may mix both forms.
/// Meshes and successfully decoded textures are reported through
/// `assets.status` via [`AssetServer::note_external_load`], without retaining another mesh
/// copy in the server.
///
/// Shared image handles are built from the maps [`LabMaterial::from_cooked`] already fitted to
/// the active tier's resident cap (`crate::texture_budget::resident_cap`), so a shared image
/// uploads no larger than the legacy loader's maps. A block-compressed chain is shared without
/// copying its levels; a material that drew the neutral fallback gets no shared images.
///
/// # Errors
///
/// A model/material/mesh cannot load or validate (any index of any generated LOD out of range
/// included), a model has no parts, or a skin has more than [`crate::MAX_JOINTS_PER_SKIN`]
/// joints. A missing or invalid texture warns and uses the same fallback as the legacy loader.
pub fn load_cooked_models_all_lods(
    server: &mut AssetServer,
    gltfs: &[AssetId],
) -> Result<Vec<CookedModelLods>, CookedModelLodsError> {
    load_cooked_models_all_lods_with(server, gltfs, CookedModelLodsOptions::default())
}

/// [`load_cooked_models_all_lods`] that also keeps the streams `options` names: the cooked
/// `COLOR_0` in each vertex's color and the unpacked morph targets on
/// [`CookedModelLodPart::morph_targets`], beside the skin. Everything else (parts, materials,
/// index LODs, skin, texture sharing, errors) is the same.
///
/// The extra streams are read from the payload the loader already decodes: no source file is
/// read, no texture is transcoded, and a GPU-ready mesh gets no tangent pass (a compact mesh
/// keeps the one MikkTSpace pass described on [`load_cooked_models_all_lods`]). Morph targets
/// are validated against the part's vertex count (index list strictly increasing and in range,
/// delta stream sizes); a GPU-ready trailing block is validated when the payload is parsed.
///
/// # Errors
///
/// As [`load_cooked_models_all_lods`]; an invalid morph target is a [`CookedModelLodsError::Load`]
/// of its mesh.
#[tracing::instrument(skip_all, fields(models = gltfs.len()))]
pub fn load_cooked_models_all_lods_with(
    server: &mut AssetServer,
    gltfs: &[AssetId],
    options: CookedModelLodsOptions,
) -> Result<Vec<CookedModelLods>, CookedModelLodsError> {
    let mut models = Vec::with_capacity(gltfs.len());
    for &gltf in gltfs {
        let id = model_id(gltf);
        let model = server.load_model(id).map_err(|source| CookedModelError::Asset {
            what: "model",
            id,
            source,
        })?;
        if model.parts.is_empty() {
            return Err(CookedModelLodsError::Empty(id));
        }
        models.push((id, model.parts, model.nodes));
    }
    let mut materials = HashMap::new();
    let mut material_order = Vec::new();
    let mut texture_ids = Vec::new();
    let mut seen_textures = HashSet::new();
    for mid in models
        .iter()
        .flat_map(|(_, parts, _)| parts)
        .filter_map(|part| part.material)
    {
        if materials.contains_key(&mid) {
            continue;
        }
        let handle = server
            .load_material(mid)
            .map_err(|source| CookedModelError::Asset {
                what: "material",
                id: mid,
                source,
            })?;
        let cooked = server.materials().get(&handle).cloned();
        if let Some(cooked) = &cooked {
            for tid in texture_slot_ids(&cooked.authored) {
                if seen_textures.insert(tid) {
                    texture_ids.push(tid);
                }
            }
        }
        material_order.push(mid);
        materials.insert(mid, cooked);
    }
    let reader = server.payload_reader();
    let mut loaded = Vec::new();
    let output = assemble(
        &reader,
        models,
        &materials,
        material_order,
        &texture_ids,
        options,
        &mut loaded,
    );
    for (id, source) in loaded {
        server.note_external_load(id, source);
    }
    output
}

/// Loads one cooked glTF like [`load_cooked_models_all_lods_with`], through a reader alone: no
/// [`AssetServer`] is borrowed, so it runs on any thread. The model manifest and the materials are
/// read from `reader` too.
///
/// Every payload that was read is appended to `loaded` with its source, on success and on error;
/// pass them to [`AssetServer::note_external_load`] on the thread that owns the server.
///
/// # Errors
///
/// As [`load_cooked_models_all_lods_with`].
#[tracing::instrument(skip_all, fields(%gltf))]
pub fn load_cooked_model_all_lods_from(
    reader: &PayloadReader,
    gltf: AssetId,
    options: CookedModelLodsOptions,
    loaded: &mut Vec<(AssetId, AssetSource)>,
) -> Result<CookedModelLods, CookedModelLodsError> {
    let id = model_id(gltf);
    let err = |what: &'static str, id: AssetId| {
        move |source: AssetLoadError| CookedModelError::Asset { what, id, source }
    };
    let (bytes, source) = reader.read(id).map_err(err("model", id))?;
    let (_, model) = regia_asset::load_model_bytes(&bytes).map_err(err("model", id))?;
    loaded.push((id, source));
    if model.parts.is_empty() {
        return Err(CookedModelLodsError::Empty(id));
    }
    let mut materials = HashMap::new();
    let mut material_order = Vec::new();
    let mut texture_ids = Vec::new();
    let mut seen_textures = HashSet::new();
    for mid in model.parts.iter().filter_map(|part| part.material) {
        if materials.contains_key(&mid) {
            continue;
        }
        let (bytes, source) = reader.read(mid).map_err(err("material", mid))?;
        let (_, cooked) = regia_asset::load_material_bytes(&bytes).map_err(err("material", mid))?;
        loaded.push((mid, source));
        texture_ids.extend(texture_slot_ids(&cooked.authored).filter(|tid| seen_textures.insert(*tid)));
        material_order.push(mid);
        materials.insert(mid, Some(cooked));
    }
    let mut models = assemble(
        reader,
        vec![(id, model.parts, model.nodes)],
        &materials,
        material_order,
        &texture_ids,
        options,
        loaded,
    )?;
    models.pop().ok_or(CookedModelLodsError::Empty(id))
}

/// Decodes the meshes and textures of resolved `models` as one batch and builds their parts and
/// material tables. Needs only the reader, so the server's caller and a background load share it.
/// Each decoded payload is appended to `loaded`, also when a later mesh fails.
fn assemble(
    reader: &PayloadReader,
    models: Vec<(AssetId, Vec<CookedModelPart>, Vec<regia_asset::CookedModelNode>)>,
    materials: &HashMap<AssetId, Option<CookedStandardMaterial>>,
    material_order: Vec<AssetId>,
    texture_ids: &[AssetId],
    options: CookedModelLodsOptions,
    loaded: &mut Vec<(AssetId, AssetSource)>,
) -> Result<Vec<CookedModelLods>, CookedModelLodsError> {
    let mesh_ids: Vec<_> = models
        .iter()
        .flat_map(|(_, parts, _)| parts)
        .map(|part| part.mesh)
        .collect();
    let (meshes, textures) = decode_all_lods_batch(reader, &mesh_ids, texture_ids, options);
    let mut slots = HashMap::new();
    for (&id, (slot, source)) in texture_ids.iter().zip(textures) {
        if let Some(source) = source {
            loaded.push((id, source));
        }
        slots.insert(id, slot);
    }
    // Build once per material across models, so derived packed images share their identities too.
    let mut built = HashMap::new();
    let mut shared = HashMap::new();
    for mid in material_order {
        let cooked = materials.get(&mid).and_then(Option::as_ref);
        let mut material = cooked_material(mid, cooked, &slots);
        if let Some(cooked) = cooked {
            share_material_images(&mut material, &cooked.authored, &mut shared);
        }
        built.insert(mid, material);
    }
    let mut meshes = meshes.into_iter();
    let mut output = Vec::with_capacity(models.len());
    for (model_asset_id, parts, nodes) in models {
        let mut model = CookedModelLods {
            nodes: nodes
                .into_iter()
                .map(|n| CookedModelLodNode {
                    name: n.name,
                    local: Mat4::from_cols_array(&n.local),
                    world: Mat4::from_cols_array(&n.world),
                    parent: n.parent.map(|p| p as usize),
                })
                .collect(),
            ..CookedModelLods::default()
        };
        let mut material_indices = HashMap::new();
        for CookedModelPart {
            mesh,
            material,
            node,
            node_index,
        } in parts
        {
            let index = *material_indices.entry(material).or_insert_with(|| {
                let index = model.materials.len();
                model.materials.push(match material {
                    Some(mid) => built
                        .get(&mid)
                        .cloned()
                        .unwrap_or_else(LabMaterial::neutral_fallback),
                    None => LabMaterial::default(),
                });
                model.material_ids.push(material);
                index
            });
            // The decode batch returns one result for each input, in order.
            let (mut part, source) = meshes.next().ok_or(CookedModelLodsError::Empty(mesh))??;
            part.authored_lod = lod_of(&node);
            part.node = node;
            part.material = index;
            if let Some((n, graph)) = node_index
                .map(|n| n as usize)
                .and_then(|n| Some((n, model.nodes.get(n)?)))
            {
                part.node_index = Some(n);
                part.local = graph.local;
                part.world = graph.world;
                part.parent = graph.parent;
                if options.node_local && part.skin.is_none() && to_node_space(&mut part, graph.world) {
                    part.vertex_space = CookedVertexSpace::Node;
                }
            }
            loaded.push((mesh, source));
            crate::upload_attribution::link_vertices_upload(&part.vertices, model_asset_id);
            model.parts.push(part);
        }
        output.push(model);
    }
    Ok(output)
}

type DecodedLods = Result<(CookedModelLodPart, AssetSource), CookedModelLodsError>;

/// Moves a model-space part into the space of a node whose world transform is `world`, undoing
/// the cook's bake. `false` (part untouched) when `world` has no usable inverse.
///
/// The cook turned positions by `W`, normals by `W`'s inverse transpose and renormalized them,
/// and generated tangents after the bake. Each is undone with the matching matrix: positions by
/// `W⁻¹`, normals by `Wᵀ` (the inverse of the inverse transpose, up to a positive scale the
/// renormalization removes), tangents (surface directions) by `W⁻¹`. The tangent sign is kept:
/// MikkTSpace takes it from the UV winding of each triangle, and the bake moves positions without
/// reordering indices or touching UVs, so a mirroring `W` leaves the sign the authored mesh had.
/// Morph deltas follow their base attribute as the cook turned them: position deltas by the
/// inverse linear part; normal deltas by `Wᵀ` divided by the length `Wᵀ` gives the cooked base
/// normal (the cook divided by the authored normal's length under its normal matrix); tangent
/// deltas by the inverse linear part, keeping their length.
fn to_node_space(part: &mut CookedModelLodPart, world: Mat4) -> bool {
    transform_to_node_space(&mut part.vertices, &mut part.morph_targets, world)
}

/// Moves model-space `vertices` and `morph_targets` into the space of a node whose world transform
/// is `world`, undoing the cook's bake. `false` (inputs untouched) when `world` has no usable
/// inverse.
pub(super) fn transform_to_node_space(
    vertices: &mut [LabVertex],
    morph_targets: &mut [regia_asset::CpuMorphTarget],
    world: Mat4,
) -> bool {
    let det = world.determinant();
    if !det.is_finite() || det.abs() < 1e-12 {
        return false;
    }
    let inverse = world.inverse();
    if !inverse.is_finite() {
        return false;
    }
    let linear_inverse = Mat3::from_mat4(inverse);
    let transpose = Mat3::from_mat4(world).transpose();
    for target in morph_targets {
        for d in &mut target.position_deltas {
            *d = (linear_inverse * Vec3::from(*d)).into();
        }
        for (d, &v) in target.normal_deltas.iter_mut().zip(&target.vertex_indices) {
            let base = vertices
                .get(v as usize)
                .map(|vertex| (transpose * Vec3::from(vertex.normal)).length())
                .filter(|l| *l > 1e-12)
                .unwrap_or(1.0);
            *d = ((transpose * Vec3::from(*d)) / base).into();
        }
        for d in &mut target.tangent_deltas {
            let from = Vec3::from(*d);
            let turned = linear_inverse * from;
            let to = turned.length();
            *d = if to > 1e-20 {
                (turned * (from.length() / to)).into()
            } else {
                [0.0; 3]
            };
        }
    }
    for vertex in vertices {
        vertex.position = inverse.transform_point3(Vec3::from(vertex.position)).into();
        let normal = (transpose * Vec3::from(vertex.normal)).normalize_or_zero();
        if normal != Vec3::ZERO {
            vertex.normal = normal.into();
        }
        let [tx, ty, tz, tw] = vertex.tangent;
        let tangent = (linear_inverse * Vec3::new(tx, ty, tz)).normalize_or_zero();
        if tangent != Vec3::ZERO {
            vertex.tangent = [tangent.x, tangent.y, tangent.z, tw];
        }
    }
    true
}

/// The compact mesh's skin, unpacked as `CookedMesh::to_cpu_mesh` unpacks it
/// (`eight_influences` from `skin_influences`).
pub(super) fn skin_from_compact(
    mesh: &CookedMesh,
) -> Result<Option<regia_asset::CpuSkin>, CookedMeshValidationError> {
    let mut skin = mesh
        .skin
        .as_ref()
        .map(|cooked| cooked.unpack(mesh.vertex_count as usize))
        .transpose()?;
    if let Some(skin) = skin.as_mut() {
        skin.eight_influences = mesh.skin_influences == regia_asset::EIGHT_SKIN_INFLUENCES;
    }
    Ok(skin)
}

/// The GPU-ready v3 trailing block's skin, unpacked as `GpuMeshView::to_cpu_mesh` unpacks it.
pub(super) fn skin_from_gpu(view: &GpuMeshView<'_>) -> Result<Option<regia_asset::CpuSkin>, GpuMeshError> {
    let Some(extras) = &view.extras else {
        return Ok(None);
    };
    let Some(cooked) = &extras.skin else {
        return Ok(None);
    };
    let bad = |e: CookedMeshValidationError| GpuMeshError::Malformed(format!("trailing block: {e}"));
    let mut skin = cooked.unpack(view.vertex_count as usize).map_err(bad)?;
    skin.eight_influences = extras.skin_influences == regia_asset::EIGHT_SKIN_INFLUENCES;
    Ok(Some(skin))
}

/// Write the four strongest influences onto `vertices`, as [`crate::CpuMesh::from_cooked`] does
/// ([`regia_asset::CpuSkin::top4`]). A skin past [`crate::MAX_JOINTS_PER_SKIN`] is refused.
fn apply_cooked_influences(
    id: AssetId,
    vertices: &mut [LabVertex],
    skin: &regia_asset::CpuSkin,
) -> Result<(), CookedModelLodsError> {
    if skin.joint_names.len() > crate::MAX_JOINTS_PER_SKIN {
        return Err(CookedModelLodsError::TooManyJoints {
            id,
            joints: skin.joint_names.len(),
            max: crate::MAX_JOINTS_PER_SKIN,
        });
    }
    for (i, vertex) in vertices.iter_mut().enumerate() {
        let (joints, weights) = skin.top4(i).unwrap_or(([0; 4], [0.0; 4]));
        vertex.joints = joints;
        vertex.weights = weights;
    }
    Ok(())
}

fn decode_all_lods_batch(
    reader: &PayloadReader,
    meshes: &[AssetId],
    textures: &[AssetId],
    options: CookedModelLodsOptions,
) -> (Vec<DecodedLods>, Vec<DecodedTexture>) {
    let jobs: Vec<(Option<DecodedLods>, Option<DecodedTexture>)> = regia_core::tasks::scope(|scope| {
        for &id in meshes {
            scope.spawn(async move { (Some(decode_lods(reader, id, options)), None) });
        }
        for &id in textures {
            scope.spawn(async move { (None, Some(decode_texture(reader, id))) });
        }
    });
    let mut meshes = Vec::with_capacity(meshes.len());
    let mut textures = Vec::with_capacity(textures.len());
    for (mesh, texture) in jobs {
        meshes.extend(mesh);
        textures.extend(texture);
    }
    (meshes, textures)
}

/// The GPU-ready v3 trailing block's morph targets, unpacked as `GpuMeshView::to_cpu_mesh`
/// unpacks them.
pub(super) fn morphs_from_gpu(
    view: &GpuMeshView<'_>,
) -> Result<Vec<regia_asset::CpuMorphTarget>, GpuMeshError> {
    let Some(extras) = &view.extras else {
        return Ok(Vec::new());
    };
    let bad = |e: CookedMeshValidationError| GpuMeshError::Malformed(format!("trailing block: {e}"));
    extras
        .morph_targets
        .iter()
        .map(|target| target.unpack(view.vertex_count as usize).map_err(bad))
        .collect()
}

/// The compact mesh's morph targets, unpacked as `CookedMesh::to_cpu_mesh` unpacks them.
pub(super) fn morphs_from_compact(
    mesh: &CookedMesh,
) -> Result<Vec<regia_asset::CpuMorphTarget>, CookedMeshValidationError> {
    mesh.morph_targets
        .iter()
        .map(|target| target.unpack(mesh.vertex_count as usize))
        .collect()
}

fn decode_lods(reader: &PayloadReader, id: AssetId, options: CookedModelLodsOptions) -> DecodedLods {
    let _span = tracing::info_span!("cooked_mesh_all_lods_decode", %id).entered();
    let err = |source: AssetLoadError| CookedModelError::Asset {
        what: "mesh",
        id,
        source,
    };
    let (bytes, source) = reader.read(id).map_err(err)?;
    let (header, payload) = regia_asset::decode_cooked_file(&bytes).map_err(|e| err(e.into()))?;
    let gpu_ready = header.type_tag == AssetTypeTag::gpu_mesh().0;
    let (vertices, indices, mut lods, skin, morph_targets, uv1) = if gpu_ready {
        let view = GpuMeshView::parse(payload).map_err(|e| err(e.into()))?;
        // Skin from the v3 trailing block, the same unpack `CpuMesh::from_cooked` reads.
        // Vertex joint slots in the payload stay zero; influences are written below.
        let skin = skin_from_gpu(&view).map_err(|e| err(e.into()))?;
        let morphs = if options.morph_targets {
            morphs_from_gpu(&view).map_err(|e| err(e.into()))?
        } else {
            Vec::new()
        };
        let uv1 = view
            .extras
            .as_ref()
            .map(|e| regia_asset::unpack_uv1_f32(&e.stream_uv1))
            .unwrap_or_default();
        let indices: Vec<u32> = view
            .indices
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| u32::from_le_bytes(*chunk))
            .collect();
        let vertices: Vec<LabVertex> = bytemuck::pod_collect_to_vec(view.vertices);
        (vertices, indices, view.info.lods.clone(), skin, morphs, uv1)
    } else if header.type_tag == AssetTypeTag::mesh().0 {
        // The legacy decode, once: MikkTSpace over LOD 0 for the one vertex array every
        // generated LOD shares, and the compact mesh's own LOD table. The skin is the
        // compact mesh's, unpacked the same way.
        let mesh = CookedMesh::from_postcard(payload).map_err(|e| err(e.into()))?;
        let skin = skin_from_compact(&mesh).map_err(|e| err(e.into()))?;
        let morphs = if options.morph_targets {
            morphs_from_compact(&mesh).map_err(|e| err(e.into()))?
        } else {
            Vec::new()
        };
        let uv1 = regia_asset::unpack_uv1_f32(&mesh.stream_uv1);
        // `gpu_mesh_from_cooked` writes `COLOR_0` (or white) into the color slot, as the
        // GPU-ready form stores it.
        let (info, vertices, indices) = gpu_mesh_from_cooked(&mesh).map_err(|e| err(e.into()))?;
        (vertices, indices, info.lods, skin, morphs, uv1)
    } else {
        // A legacy `CpuMesh` entry has no LOD table; anything else is the legacy type error.
        // That postcard form does not carry a skin (`CpuMesh::from_postcard` leaves it empty).
        let loaded = regia_asset::load_mesh_bytes(&bytes).map_err(err)?;
        let skin = loaded.mesh.skin.clone();
        let uv1 = loaded.mesh.uv1.clone();
        let mut mesh = lab_mesh(&loaded.mesh, 0);
        // `load_mesh_bytes` validated the stream: one color per vertex, or none.
        for (v, c) in mesh.vertices.iter_mut().zip(&loaded.mesh.colors) {
            v.color = *c;
        }
        let morphs = if options.morph_targets {
            loaded.mesh.morph_targets.clone()
        } else {
            Vec::new()
        };
        (mesh.vertices, mesh.indices, Vec::new(), skin, morphs, uv1)
    };
    // Every form carries `COLOR_0` (or white) in the color slot (ADR-7919). The default
    // cooked draw writes white like `lab_mesh_from_gpu` and the legacy loader (`specs/13` § 8),
    // so a colored mesh draws the same through either loader; the opt-in keeps the stream
    // (ADR-12559).
    let mut vertices = vertices;
    if !options.vertex_colors {
        for v in &mut vertices {
            v.color = [1.0; 4];
        }
    }
    if let Some(skin) = &skin {
        apply_cooked_influences(id, &mut vertices, skin)?;
    }
    let vertex_count = u32::try_from(vertices.len()).unwrap_or(u32::MAX);
    if let Some((at, &index)) = indices
        .iter()
        .enumerate()
        .find(|&(_, &index)| index >= vertex_count)
    {
        return Err(err(GpuMeshError::IndexOutOfRange {
            index,
            at,
            vertex_count,
        }
        .into())
        .into());
    }
    if lods.is_empty() {
        lods.push(GpuMeshLod {
            screen_relative_size: 1.0,
            first_index: 0,
            index_count: u32::try_from(indices.len()).unwrap_or(u32::MAX),
        });
    }
    let part = CookedModelLodPart {
        node: String::new(),
        mesh_id: id,
        authored_lod: 0,
        material: 0,
        node_index: None,
        local: Mat4::IDENTITY,
        world: Mat4::IDENTITY,
        parent: None,
        vertex_space: CookedVertexSpace::Model,
        vertices,
        indices,
        index_lods: lods,
        skin,
        morph_targets,
        uv1,
    };
    if let Some(form) = regia_asset::cooked_pack::MeshForm::of(header.type_tag) {
        reader.note_mesh_form(form, &source);
    }
    Ok((part, source))
}

/// A shared handle for one fitted slot. A block-compressed chain wins (its levels are views of
/// the same cooked bytes the material holds, so sharing copies no texels); otherwise the fitted
/// RGBA8 pixels. `None` when the material has neither.
fn shared_image(
    rgba: Option<&LabTexture>,
    chain: Option<&CompressedTexture>,
    srgb: bool,
) -> Option<MaterialImage> {
    let built = match (chain, rgba) {
        (Some(chain), _) => SharedImage::new(
            chain.width,
            chain.height,
            Vec::new(),
            Some(Arc::new(chain.clone())),
            srgb,
        ),
        (None, Some(t)) => SharedImage::rgba(t.width, t.height, t.rgba.clone(), srgb),
        (None, None) => return None,
    };
    match built {
        Ok(image) => Some(MaterialImage::Shared(image)),
        Err(error) => {
            tracing::warn!(%error, "cooked image cannot be shared");
            None
        }
    }
}

/// Shared handles for the four base slots, one per (image, color space) across the batch.
///
/// Built from the maps [`LabMaterial::from_cooked`] left on `material`, which are already
/// fitted to the resident cap; the frame binds `images` instead of those maps and does not
/// fit again. A slot the material does not draw (the neutral fallback, a map that did not
/// load) gets no handle. The packed detail and aux slots share only a cooked chain the
/// material already holds (the `Arc` itself); RGBA8 detail and aux images keep the legacy
/// per-material packing at upload, so no packed copy stays in RAM.
fn share_material_images(
    material: &mut LabMaterial,
    authored: &regia_asset::MaterialAssetRon,
    shared: &mut HashMap<(AssetId, bool), Option<MaterialImage>>,
) {
    let maps = material.compressed.clone();
    let maps = maps.as_deref();
    let base = [
        (
            &authored.base.base_color_map,
            material.albedo.as_ref(),
            maps.and_then(|m| m.albedo.as_ref()),
            true,
        ),
        (
            &authored.base.normal_map,
            material.normal_map.as_ref(),
            maps.and_then(|m| m.normal.as_ref()),
            false,
        ),
        (
            &authored.base.orm_map,
            material.occlusion_map.as_ref(),
            maps.and_then(|m| m.occlusion.as_ref()),
            false,
        ),
        (
            &authored.base.emissive_map,
            material.emissive_map.as_ref(),
            maps.and_then(|m| m.emissive.as_ref()),
            true,
        ),
    ];
    let [albedo, normal, occlusion, emissive] = base.map(|(slot, rgba, chain, srgb)| {
        let Some(TextureSlot::Asset(id)) = slot else {
            return None;
        };
        if rgba.is_none() && chain.is_none() {
            return None;
        }
        shared
            .entry((*id, srgb))
            .or_insert_with(|| shared_image(rgba, chain, srgb))
            .clone()
    });
    let packed = |chain: Option<&Arc<CompressedTexture>>| {
        let chain = chain?;
        SharedImage::new(
            chain.width,
            chain.height,
            Vec::new(),
            Some(Arc::clone(chain)),
            false,
        )
        .ok()
        .map(MaterialImage::Shared)
    };
    material.images.detail = packed(maps.and_then(|m| m.detail.as_ref()));
    material.images.detail_normal = packed(maps.and_then(|m| m.detail_normal.as_ref()));
    material.images.aux = packed(maps.and_then(|m| m.aux.as_ref()));
    material.images.albedo = albedo;
    material.images.normal = normal;
    material.images.occlusion = occlusion;
    material.images.emissive = emissive;
}
