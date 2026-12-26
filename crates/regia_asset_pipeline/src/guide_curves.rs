// SPDX-License-Identifier: MPL-2.0
//! Shared glTF 2.0 guide-curve reader for hair grooms and feather-card generation (ADR-15803).
//!
//! Reads guide curves from:
//! - glTF line primitives (`Mode::LineStrip`, `Mode::Lines`, `Mode::LineLoop`) on any node;
//! - combined mesh + guide glTF files using the reserved node naming convention
//!   (`guides_<group>`, `guide_<name>`, `groom_<group>`, bare `guides`/`groom`, or node extras
//!   `guide_curves: true` / `guide_group: "<name>"`).
//!
//! When a glTF also contains triangle meshes (rigid or skinned), each guide root (`points[0]`) is
//! bound to the closest triangle `(submesh, triangle_id, barycentric)` in the same coordinate frame
//! (`Forward::Convert` / `Forward::Keep` and `scale`), and skinned triangle influences are
//! barycentrically blended onto the root so downstream strand and feather-card pipelines follow
//! skeletal animation.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use regia_asset::groom::{
    DEFAULT_ROOT_WIDTH_M, DEFAULT_TIP_WIDTH_M, GROOM_FORMAT_VERSION, GroomAsset, GroomBindingMeshTriangle,
    GroomGuideCurve, GroomInterpolation, GroomRootBinding, GroomShading, MAX_GROOM_GUIDES,
    MAX_GROOM_TOTAL_POINTS, MAX_POINT_WIDTH_M, MAX_POINTS_PER_GUIDE, bind_point_to_triangles,
};
use regia_core::math::Mat4;
use serde_json::{Value, json};
use tracing::instrument;

use crate::Forward;
use crate::gltf_import::{checked_parse, disk_buffers, reject_hostile_glb_header, reject_hostile_uris};
use crate::gltf_normalize::{Normalized, is_fallback_buffer, normalize};

/// Options controlling how [`read_guide_curves_from_path`] and [`read_guide_curves_from_bytes`]
/// extract guide curves and bind them to a mesh.
#[derive(Clone, Debug, PartialEq)]
pub struct GuideReadOptions {
    /// Coordinate-frame conversion (`Forward::Convert` rotates glTF +Z to Regia -Z).
    pub forward: Forward,
    /// Uniform import scale applied to positions and per-point widths (must be finite and > 0).
    pub scale: f32,
    /// Fallback root diameter in meters when neither `_WIDTH` nor `_RADIUS` is authored.
    pub default_root_width_m: f32,
    /// Fallback tip diameter in meters when neither `_WIDTH` nor `_RADIUS` is authored.
    pub default_tip_width_m: f32,
    /// Bind each guide root to the closest triangle of any triangle mesh in the same glTF.
    pub bind_to_mesh: bool,
    /// Optional exact group filter (for example `Some("down")` for a feather layer).
    pub group_filter: Option<String>,
    /// When `true`, only nodes matching the guide naming convention (`guides_*`, `guide_*`,
    /// `groom_*`, or node extras `guide_curves: true`) are read as guides.
    pub require_named_guide_nodes: bool,
}

impl Default for GuideReadOptions {
    fn default() -> Self {
        Self {
            forward: Forward::Convert,
            scale: 1.0,
            default_root_width_m: DEFAULT_ROOT_WIDTH_M,
            default_tip_width_m: DEFAULT_TIP_WIDTH_M,
            bind_to_mesh: true,
            group_filter: None,
            require_named_guide_nodes: false,
        }
    }
}

/// How guide nodes were identified in the source glTF.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuideImportSourceMode {
    /// All guides came from generic line primitives (nodes without a guide naming prefix/extra).
    LinePrimitives,
    /// All guides came from nodes matching the guide naming convention (`guides_*`, `guide_*`,
    /// `groom_*`, or node extras).
    NamedGuideNodes,
    /// Guides came from both named guide nodes and generic line-primitive nodes.
    Mixed,
}

impl GuideImportSourceMode {
    /// Stable lowercase wire name for reports and agent responses.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::LinePrimitives => "line_primitives",
            Self::NamedGuideNodes => "named_guide_nodes",
            Self::Mixed => "mixed",
        }
    }
}

/// One guide curve extracted from a glTF source, carrying optional mesh binding and skin weights
/// for both hair groom authoring and feather-card generation.
#[derive(Clone, Debug, PartialEq)]
pub struct ImportedGuideCurve {
    /// Logical group name (for example `"hair"`, `"bangs"`, `"down"`, `"contour"`, `"flight"`).
    pub group: String,
    /// Source glTF node name.
    pub node_name: String,
    /// World-baked control points from root to tip, in meters.
    pub points: Vec<[f32; 3]>,
    /// Per-point strand diameters in meters (`widths.len() == points.len()`).
    pub widths: Vec<f32>,
    /// Root UV from the guide primitive's `TEXCOORD_0` or interpolated from the bound triangle.
    pub root_uv: Option<[f32; 2]>,
    /// Closest triangle root binding on the binding mesh, if present and enabled.
    pub root_binding: Option<GroomRootBinding>,
    /// Distance in meters from the guide root to its projected point on the bound triangle.
    pub root_bind_distance_m: Option<f32>,
    /// Top four joint indices at the guide root when bound to a skinned mesh (or skinned guide).
    pub root_skin_joints: Option<[u16; 4]>,
    /// Normalized weights corresponding to [`Self::root_skin_joints`].
    pub root_skin_weights: Option<[f32; 4]>,
}

impl ImportedGuideCurve {
    /// Converts this imported curve into a [`GroomGuideCurve`] for `.groom.ron` serialization.
    #[must_use]
    pub fn to_groom_curve(&self) -> GroomGuideCurve {
        GroomGuideCurve {
            group: self.group.clone(),
            points: self.points.clone(),
            widths: self.widths.clone(),
            root_binding: self.root_binding,
        }
    }
}

/// Summary of the triangle binding mesh discovered alongside the guides in a glTF file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BindingMeshSummary {
    /// Name of the first binding mesh node.
    pub node_name: String,
    /// Total triangles collected across all binding submeshes.
    pub triangle_count: u32,
    /// Number of triangle submeshes collected.
    pub submesh_count: u32,
    /// Whether any binding submesh carried skinning (`JOINTS_0` and `WEIGHTS_0`).
    pub skinned: bool,
}

/// Complete result of reading guide curves from a glTF source.
#[derive(Clone, Debug, PartialEq)]
pub struct ImportedGuideSet {
    /// Extracted guide curves in deterministic document traversal order.
    pub guides: Vec<ImportedGuideCurve>,
    /// Summary of the triangle binding mesh found in the glTF, if any.
    pub binding_mesh: Option<BindingMeshSummary>,
    /// How the guide nodes were selected.
    pub source_mode: GuideImportSourceMode,
    /// Non-fatal diagnostics (for example degenerate curves skipped or invalid width attributes).
    pub warnings: Vec<String>,
}

/// Errors returned by the shared guide-curve reader and groom importer.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum GuideReadError {
    /// File could not be read or written.
    #[error("groom_io: {0}")]
    Io(String),
    /// Malformed or unsupported glTF/GLB input.
    #[error("groom_gltf: {0}")]
    Gltf(String),
    /// The glTF file contained no usable guide curves matching the options.
    #[error("groom_no_guides: glTF file contains no valid guide curves")]
    NoGuides,
    /// Invalid options, caps exceeded, or invalid resulting groom.
    #[error("groom_invalid: {0}")]
    Invalid(String),
}

impl GuideReadError {
    /// Stable lowercase protocol error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Io(_) => "groom_io",
            Self::Gltf(_) => "groom_gltf",
            Self::NoGuides => "groom_no_guides",
            Self::Invalid(_) => "groom_invalid",
        }
    }
}

/// Internal representation of a binding-mesh triangle with optional UVs and skin influences.
struct BindingTriangleData {
    geom: GroomBindingMeshTriangle,
    uvs: Option<[[f32; 2]; 3]>,
    joints: Option<[[u16; 4]; 3]>,
    weights: Option<[[f32; 4]; 3]>,
}

/// Reads guide curves (and optional skinned binding mesh) from a `.gltf` or `.glb` file on disk.
///
/// # Errors
/// Returns [`GuideReadError`] on I/O, glTF parse, invalid option, or missing guide errors.
#[instrument(skip_all, fields(path = %source.display()))]
pub fn read_guide_curves_from_path(
    source: &Path,
    options: &GuideReadOptions,
) -> Result<ImportedGuideSet, GuideReadError> {
    let meta = std::fs::metadata(source)
        .map_err(|e| GuideReadError::Io(format!("cannot read {}: {e}", source.display())))?;
    if !meta.is_file() {
        return Err(GuideReadError::Io(format!(
            "{} is not a regular file",
            source.display()
        )));
    }
    let bytes = std::fs::read(source)
        .map_err(|e| GuideReadError::Io(format!("cannot read {}: {e}", source.display())))?;
    read_guide_curves_from_bytes(&bytes, source.parent(), options)
}

/// Reads guide curves from in-memory `.gltf` or `.glb` bytes.
///
/// `base_dir` is used to resolve external buffer URIs for `.gltf` files (`None` for self-contained
/// `.glb` or data-URI `.gltf`).
///
/// # Errors
/// Returns [`GuideReadError`] on malformed glTF, invalid options, or missing guide curves.
pub fn read_guide_curves_from_bytes(
    bytes: &[u8],
    base_dir: Option<&Path>,
    options: &GuideReadOptions,
) -> Result<ImportedGuideSet, GuideReadError> {
    validate_options(options)?;
    let (document, buffers, raw) = open_guide_gltf(bytes, base_dir)?;
    extract_guides_from_document(&document, &buffers, &raw, options)
}

/// Imports a `.gltf` or `.glb` file into a validated [`GroomAsset`] alongside the raw
/// [`ImportedGuideSet`].
///
/// # Errors
/// Returns [`GuideReadError`] if reading, binding or validating the groom fails.
#[instrument(skip_all, fields(path = %source.display()))]
pub fn import_groom_from_gltf_path(
    source: &Path,
    binding_mesh_rel: Option<String>,
    name: Option<String>,
    options: &GuideReadOptions,
    interpolation: GroomInterpolation,
    shading: GroomShading,
) -> Result<(GroomAsset, ImportedGuideSet), GuideReadError> {
    let bytes = std::fs::read(source)
        .map_err(|e| GuideReadError::Io(format!("cannot read {}: {e}", source.display())))?;
    let default_name = name.or_else(|| source.file_stem().and_then(|s| s.to_str()).map(str::to_string));
    import_groom_from_gltf_bytes(
        &bytes,
        source.parent(),
        binding_mesh_rel,
        default_name,
        options,
        interpolation,
        shading,
    )
}

/// Imports in-memory `.gltf` or `.glb` bytes into a validated [`GroomAsset`].
///
/// # Errors
/// Returns [`GuideReadError`] if reading, binding or validating the groom fails.
pub fn import_groom_from_gltf_bytes(
    bytes: &[u8],
    base_dir: Option<&Path>,
    binding_mesh_rel: Option<String>,
    name: Option<String>,
    options: &GuideReadOptions,
    interpolation: GroomInterpolation,
    shading: GroomShading,
) -> Result<(GroomAsset, ImportedGuideSet), GuideReadError> {
    let imported = read_guide_curves_from_bytes(bytes, base_dir, options)?;
    let guides: Vec<GroomGuideCurve> = imported
        .guides
        .iter()
        .map(ImportedGuideCurve::to_groom_curve)
        .collect();
    let groom = GroomAsset {
        format_version: GROOM_FORMAT_VERSION,
        name: name.unwrap_or_default(),
        binding_mesh: binding_mesh_rel,
        guides,
        interpolation,
        shading,
    };
    groom
        .validate()
        .map_err(|e| GuideReadError::Invalid(e.to_string()))?;
    Ok((groom, imported))
}

fn validate_options(options: &GuideReadOptions) -> Result<(), GuideReadError> {
    if !(options.scale.is_finite() && options.scale > 0.0) {
        return Err(GuideReadError::Invalid(
            "scale must be finite and > 0".to_string(),
        ));
    }
    if !(options.default_root_width_m.is_finite()
        && options.default_root_width_m > 0.0
        && options.default_root_width_m <= MAX_POINT_WIDTH_M)
    {
        return Err(GuideReadError::Invalid(format!(
            "default_root_width_m must be finite and in (0, {MAX_POINT_WIDTH_M}]"
        )));
    }
    if !(options.default_tip_width_m.is_finite()
        && options.default_tip_width_m > 0.0
        && options.default_tip_width_m <= MAX_POINT_WIDTH_M)
    {
        return Err(GuideReadError::Invalid(format!(
            "default_tip_width_m must be finite and in (0, {MAX_POINT_WIDTH_M}]"
        )));
    }
    Ok(())
}

fn open_guide_gltf(
    bytes: &[u8],
    base_dir: Option<&Path>,
) -> Result<(gltf::Document, Vec<Vec<u8>>, Value), GuideReadError> {
    reject_hostile_glb_header(bytes).map_err(GuideReadError::Gltf)?;
    let parsed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (gltf_doc, raw) = checked_parse(bytes)?;
        let buffers = if let Some(base) = base_dir {
            disk_buffers(&gltf_doc, &raw, base)?
        } else {
            reject_hostile_uris(&gltf_doc.document, None)?;
            let mut blob = gltf_doc.blob.clone();
            let mut bufs = Vec::new();
            for buffer in gltf_doc.document.buffers() {
                if is_fallback_buffer(&raw, buffer.index()) {
                    bufs.push(Vec::new());
                    continue;
                }
                let data = gltf::buffer::Data::from_source_and_blob(buffer.source(), None, &mut blob)
                    .map_err(|e| crate::ImportError::Gltf(e.to_string()))?;
                if data.len() < buffer.length() {
                    return Err(crate::ImportError::Gltf(format!(
                        "buffer {} has {} bytes, the file declares {}",
                        buffer.index(),
                        data.len(),
                        buffer.length()
                    )));
                }
                bufs.push(data.0);
            }
            bufs
        };
        let Normalized {
            document, buffers, ..
        } = normalize(gltf_doc.document, &raw, buffers)?;
        Ok::<_, crate::ImportError>((document, buffers, raw))
    }));
    match parsed {
        Ok(Ok(ok)) => Ok(ok),
        Ok(Err(e)) => Err(GuideReadError::Gltf(e.to_string())),
        Err(_) => Err(GuideReadError::Gltf(
            "glTF parser panicked on malformed input".to_string(),
        )),
    }
}

fn root_mat4(forward: Forward, scale: f32) -> Mat4 {
    let s = scale;
    let (x, z) = match forward {
        Forward::Convert => (-s, -s),
        Forward::Keep => (s, s),
    };
    Mat4::from_cols_array(&[
        x, 0.0, 0.0, 0.0, 0.0, s, 0.0, 0.0, 0.0, 0.0, z, 0.0, 0.0, 0.0, 0.0, 1.0,
    ])
}

fn transform_pt(m: &Mat4, p: [f32; 3]) -> [f32; 3] {
    let v = m.transform_point3(regia_core::math::Vec3::from_array(p));
    [v.x, v.y, v.z]
}

fn node_extras(raw: &Value, node_index: usize) -> Option<&Value> {
    raw.get("nodes")?.get(node_index)?.get("extras")
}

/// Reads a scalar f32 attribute (such as `_WIDTH` or `_RADIUS`) from a primitive if present and
/// matching `vertex_count`.
fn read_scalar_f32_attr(
    primitive: &gltf::mesh::Primitive<'_>,
    semantic_name: &str,
    buffers: &[Vec<u8>],
    vertex_count: usize,
) -> Option<Vec<f32>> {
    // The `gltf` crate strips the leading `_` from application-specific attribute semantics
    // (e.g., `"_WIDTH"` is exposed as `Semantic::Extras("WIDTH")`).
    let stripped = semantic_name.strip_prefix('_').unwrap_or(semantic_name);
    let accessor = primitive
        .get(&gltf::Semantic::Extras(stripped.to_string()))
        .or_else(|| primitive.get(&gltf::Semantic::Extras(semantic_name.to_string())))?;
    if accessor.data_type() != gltf::accessor::DataType::F32
        || accessor.dimensions() != gltf::accessor::Dimensions::Scalar
        || accessor.count() != vertex_count
    {
        return None;
    }
    let iter = gltf::accessor::Iter::<f32>::new(accessor, |buf| buffers.get(buf.index()).map(Vec::as_slice))?;
    let vals: Vec<f32> = iter.collect();
    (vals.len() == vertex_count).then_some(vals)
}

/// Intermediate guide curve extracted prior to root binding.
struct RawCurve {
    group: String,
    node_name: String,
    points: Vec<[f32; 3]>,
    explicit_widths: Option<Vec<f32>>,
    root_uv: Option<[f32; 2]>,
    root_joints: Option<[u16; 4]>,
    root_weights: Option<[f32; 4]>,
    undirected_lines: bool,
}

fn extract_guides_from_document(
    document: &gltf::Document,
    buffers: &[Vec<u8>],
    raw: &Value,
    options: &GuideReadOptions,
) -> Result<ImportedGuideSet, GuideReadError> {
    let node_parents = crate::gltf_anim::node_parents(document, document.nodes().len());
    let skin_layouts: Vec<Option<crate::gltf_anim::SkinJointLayout>> = document
        .skins()
        .map(|skin| crate::gltf_anim::skin_joint_layout(document, &skin, &node_parents).ok())
        .collect();
    let node_worlds = crate::gltf_anim::node_worlds(document).unwrap_or_default();
    let skin_bakes: Vec<Mat4> = document
        .skins()
        .map(|skin| {
            crate::gltf_anim::skin_bake_matrix(
                document,
                skin.index(),
                &node_worlds,
                options.forward,
                options.scale,
            )
        })
        .collect();

    let scene = document.default_scene().or_else(|| document.scenes().next());
    let roots: Vec<gltf::Node<'_>> = match scene {
        Some(s) => s.nodes().collect(),
        None => document
            .nodes()
            .filter(|n| node_parents.get(n.index()).copied().flatten().is_none())
            .collect(),
    };

    let mut raw_curves: Vec<RawCurve> = Vec::new();
    let mut binding_tris: Vec<BindingTriangleData> = Vec::new();
    let mut first_mesh_node: Option<String> = None;
    let mut submesh_count = 0u32;
    let mut any_skinned_mesh = false;
    let mut saw_named = false;
    let mut saw_generic = false;
    let mut warnings = Vec::new();

    let root_xf = root_mat4(options.forward, options.scale);
    let mut stack: Vec<(gltf::Node<'_>, Mat4)> = roots.into_iter().rev().map(|n| (n, root_xf)).collect();

    while let Some((node, parent_xf)) = stack.pop() {
        let local = Mat4::from_cols_array_2d(&node.transform().matrix());
        let world = parent_xf * local;
        for child in node.children().collect::<Vec<_>>().into_iter().rev() {
            stack.push((child, world));
        }

        let name = node.name().unwrap_or("Unnamed");
        if name.starts_with("socket_") || name.starts_with("collision_") {
            continue;
        }
        let Some(mesh) = node.mesh() else {
            continue;
        };

        let extras = node_extras(raw, node.index());
        let extra_group = extras
            .and_then(|e| e.get("guide_group"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let extra_is_guide = extras
            .and_then(|e| e.get("guide_curves"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let named_group = regia_asset::parse_guide_node_group(name);
        let is_named_guide = named_group.is_some() || extra_is_guide || extra_group.is_some();

        let (bake_xf, skin_layout) = match node.skin() {
            Some(skin) => {
                let xf = skin_bakes.get(skin.index()).copied().unwrap_or(world);
                let layout = skin_layouts.get(skin.index()).and_then(Option::as_ref);
                (xf, layout)
            }
            None => (world, None),
        };

        for primitive in mesh.primitives() {
            match primitive.mode() {
                gltf::mesh::Mode::LineStrip | gltf::mesh::Mode::Lines | gltf::mesh::Mode::LineLoop => {
                    if options.require_named_guide_nodes && !is_named_guide {
                        continue;
                    }
                    let group = extra_group
                        .or(named_group)
                        .or_else(|| (!name.is_empty() && name != "Unnamed").then_some(name))
                        .unwrap_or("default")
                        .to_string();
                    if options.group_filter.as_deref().is_some_and(|want| want != group) {
                        continue;
                    }
                    if is_named_guide {
                        saw_named = true;
                    } else {
                        saw_generic = true;
                    }
                    extract_line_primitive(
                        &primitive,
                        buffers,
                        &bake_xf,
                        skin_layout,
                        options.scale,
                        &group,
                        name,
                        &mut raw_curves,
                        &mut warnings,
                    )?;
                }
                gltf::mesh::Mode::Triangles if !is_named_guide => {
                    // Only bind against LOD0 or untagged triangle meshes (skip higher LOD levels).
                    if matches!(crate::gltf_conventions::parse_lod_name(name), Some((_, lvl)) if lvl > 0) {
                        continue;
                    }
                    let added = extract_binding_triangles(
                        &primitive,
                        buffers,
                        &bake_xf,
                        skin_layout,
                        submesh_count,
                        &mut binding_tris,
                    );
                    if added.0 > 0 {
                        if first_mesh_node.is_none() {
                            first_mesh_node = Some(name.to_string());
                        }
                        any_skinned_mesh |= added.1;
                        submesh_count = submesh_count.saturating_add(1);
                    }
                }
                _ => {}
            }
        }
    }

    if raw_curves.is_empty() {
        return Err(GuideReadError::NoGuides);
    }

    let binding_geoms: Vec<GroomBindingMeshTriangle> = binding_tris.iter().map(|t| t.geom).collect();
    let mut guides = Vec::with_capacity(raw_curves.len());
    let mut total_points = 0usize;

    for mut curve in raw_curves {
        // For undirected edge-soup components with no explicit directed root, orient the endpoint
        // closest to the binding mesh as root.
        if curve.undirected_lines && !binding_geoms.is_empty() && curve.points.len() >= 2 {
            let start_d =
                bind_point_to_triangles(curve.points[0], &binding_geoms).map_or(f32::INFINITY, |(_, d)| d);
            let end_d =
                bind_point_to_triangles(*curve.points.last().unwrap_or(&curve.points[0]), &binding_geoms)
                    .map_or(f32::INFINITY, |(_, d)| d);
            if end_d + 1e-5 < start_d {
                curve.points.reverse();
                if let Some(ws) = &mut curve.explicit_widths {
                    ws.reverse();
                }
            }
        }

        if curve.points.len() < 2 {
            warnings.push(format!(
                "skipped curve in node `{}` with fewer than 2 points",
                curve.node_name
            ));
            continue;
        }
        if curve.points.len() > MAX_POINTS_PER_GUIDE {
            return Err(GuideReadError::Invalid(format!(
                "curve in node `{}` has {} points (limit {MAX_POINTS_PER_GUIDE})",
                curve.node_name,
                curve.points.len()
            )));
        }
        let arc_len: f32 = curve.points.windows(2).map(|w| seg_len(w[0], w[1])).sum();
        if !(arc_len.is_finite() && arc_len >= 1e-6) {
            warnings.push(format!(
                "skipped degenerate zero-length curve in node `{}`",
                curve.node_name
            ));
            continue;
        }

        total_points = total_points.saturating_add(curve.points.len());
        if total_points > MAX_GROOM_TOTAL_POINTS {
            return Err(GuideReadError::Invalid(format!(
                "total control points exceed limit {MAX_GROOM_TOTAL_POINTS}"
            )));
        }

        let widths = match curve.explicit_widths {
            Some(ws) if ws.len() == curve.points.len() => ws,
            _ => tapered_widths(
                &curve.points,
                options.default_root_width_m,
                options.default_tip_width_m,
            ),
        };

        let (root_binding, root_bind_distance_m, bound_uv, bound_joints, bound_weights) =
            if options.bind_to_mesh && !binding_geoms.is_empty() {
                if let Some((binding, dist)) = bind_point_to_triangles(curve.points[0], &binding_geoms) {
                    let tri = binding_tris.iter().find(|t| {
                        t.geom.submesh == binding.submesh && t.geom.triangle_id == binding.triangle_id
                    });
                    let uv = tri
                        .and_then(|t| t.uvs)
                        .map(|uvs| interp_uv(uvs, binding.barycentric));
                    let (joints, weights) =
                        tri.and_then(|t| t.joints.zip(t.weights))
                            .map_or((None, None), |(j, w)| {
                                let (bj, bw) = blend_triangle_skin(j, w, binding.barycentric);
                                (Some(bj), Some(bw))
                            });
                    (Some(binding), Some(dist), uv, joints, weights)
                } else {
                    (None, None, None, None, None)
                }
            } else {
                (None, None, None, None, None)
            };

        guides.push(ImportedGuideCurve {
            group: curve.group,
            node_name: curve.node_name,
            points: curve.points,
            widths,
            root_uv: curve.root_uv.or(bound_uv),
            root_binding,
            root_bind_distance_m,
            root_skin_joints: curve.root_joints.or(bound_joints),
            root_skin_weights: curve.root_weights.or(bound_weights),
        });
        if guides.len() > MAX_GROOM_GUIDES {
            return Err(GuideReadError::Invalid(format!(
                "guide count exceeds limit {MAX_GROOM_GUIDES}"
            )));
        }
    }

    if guides.is_empty() {
        return Err(GuideReadError::NoGuides);
    }

    let source_mode = match (saw_named, saw_generic) {
        (true, false) => GuideImportSourceMode::NamedGuideNodes,
        (false, true) => GuideImportSourceMode::LinePrimitives,
        _ => GuideImportSourceMode::Mixed,
    };

    let binding_mesh = first_mesh_node.map(|node_name| BindingMeshSummary {
        node_name,
        triangle_count: binding_tris.len() as u32,
        submesh_count,
        skinned: any_skinned_mesh,
    });

    Ok(ImportedGuideSet {
        guides,
        binding_mesh,
        source_mode,
        warnings,
    })
}

#[allow(clippy::too_many_arguments)]
fn extract_line_primitive(
    primitive: &gltf::mesh::Primitive<'_>,
    buffers: &[Vec<u8>],
    bake_xf: &Mat4,
    skin_layout: Option<&crate::gltf_anim::SkinJointLayout>,
    scale: f32,
    group: &str,
    node_name: &str,
    out: &mut Vec<RawCurve>,
    warnings: &mut Vec<String>,
) -> Result<(), GuideReadError> {
    let reader = primitive.reader(|buf| buffers.get(buf.index()).map(Vec::as_slice));
    let Some(pos_iter) = reader.read_positions() else {
        warnings.push(format!(
            "node `{node_name}`: line primitive has no POSITION attribute"
        ));
        return Ok(());
    };
    let positions: Vec<[f32; 3]> = pos_iter.map(|p| transform_pt(bake_xf, p)).collect();
    if positions.len() < 2 {
        return Ok(());
    }

    let uvs: Option<Vec<[f32; 2]>> = reader
        .read_tex_coords(0)
        .map(|tc| tc.into_f32().collect::<Vec<_>>())
        .filter(|v| v.len() == positions.len());
    let (joints, weights) = read_vertex_skin(&reader, positions.len(), skin_layout);

    let widths_per_vertex: Option<Vec<f32>> =
        if let Some(w) = read_scalar_f32_attr(primitive, "_WIDTH", buffers, positions.len()) {
            scale_valid_widths(&w, scale, warnings, node_name, "_WIDTH")
        } else if let Some(r) = read_scalar_f32_attr(primitive, "_RADIUS", buffers, positions.len()) {
            let diams: Vec<f32> = r.into_iter().map(|v| v * 2.0).collect();
            scale_valid_widths(&diams, scale, warnings, node_name, "_RADIUS")
        } else {
            None
        };

    let indices: Vec<u32> = match reader.read_indices() {
        Some(idx) => idx.into_u32().collect(),
        None => (0..positions.len() as u32).collect(),
    };

    let push_chain = |chain: &[usize], undirected: bool, out: &mut Vec<RawCurve>| {
        if chain.len() < 2 {
            return;
        }
        let points: Vec<[f32; 3]> = chain.iter().map(|&i| positions[i]).collect();
        let explicit_widths = widths_per_vertex
            .as_ref()
            .map(|ws| chain.iter().map(|&i| ws[i]).collect::<Vec<_>>());
        let first = chain[0];
        let root_uv = uvs.as_ref().and_then(|u| u.get(first).copied());
        let root_joints = joints.as_ref().and_then(|j| j.get(first).copied());
        let root_weights = weights.as_ref().and_then(|w| w.get(first).copied());
        out.push(RawCurve {
            group: group.to_string(),
            node_name: node_name.to_string(),
            points,
            explicit_widths,
            root_uv,
            root_joints,
            root_weights,
            undirected_lines: undirected,
        });
    };

    match primitive.mode() {
        gltf::mesh::Mode::LineStrip => {
            let chain: Vec<usize> = indices
                .iter()
                .filter_map(|&i| ((i as usize) < positions.len()).then_some(i as usize))
                .collect();
            push_chain(&chain, false, out);
        }
        gltf::mesh::Mode::LineLoop => {
            let mut chain: Vec<usize> = indices
                .iter()
                .filter_map(|&i| ((i as usize) < positions.len()).then_some(i as usize))
                .collect();
            if chain.len() >= 2 {
                chain.push(chain[0]);
                push_chain(&chain, false, out);
            }
        }
        gltf::mesh::Mode::Lines => {
            let mut pairs = Vec::with_capacity(indices.len() / 2);
            for &[a, b] in indices.as_chunks::<2>().0 {
                let (a, b) = (a as usize, b as usize);
                if a < positions.len() && b < positions.len() && a != b {
                    pairs.push((a, b));
                }
            }
            for (chain, undirected) in reconstruct_line_chains(&pairs, &positions) {
                push_chain(&chain, undirected, out);
            }
        }
        _ => {}
    }
    Ok(())
}

fn scale_valid_widths(
    raw: &[f32],
    scale: f32,
    warnings: &mut Vec<String>,
    node_name: &str,
    attr: &str,
) -> Option<Vec<f32>> {
    let mut scaled = Vec::with_capacity(raw.len());
    for &w in raw {
        let s = w * scale;
        if !(s.is_finite() && s > 0.0 && s <= MAX_POINT_WIDTH_M) {
            warnings.push(format!(
                "node `{node_name}`: ignored invalid `{attr}` value {w}; falling back to default taper"
            ));
            return None;
        }
        scaled.push(s);
    }
    Some(scaled)
}

/// Reconstructs ordered polylines from glTF `Mode::Lines` vertex-index pairs.
///
/// Welds coincident vertices (within 1 µm) so unindexed segment soup chains cleanly, preserves
/// directed segment orientation whenever chains are authored consistently root-to-tip, and splits
/// deterministically at branch points (degree > 2) or cycles.
fn reconstruct_line_chains(pairs: &[(usize, usize)], positions: &[[f32; 3]]) -> Vec<(Vec<usize>, bool)> {
    if pairs.is_empty() {
        return Vec::new();
    }

    // Quantize positions to 1 µm grid for welding duplicated vertices in unindexed line buffers.
    let mut key_to_rep: HashMap<[i64; 3], usize> = HashMap::new();
    let mut vertex_to_rep: Vec<usize> = Vec::with_capacity(positions.len());
    for (idx, p) in positions.iter().enumerate() {
        let key = [
            (f64::from(p[0]) * 1e6).round() as i64,
            (f64::from(p[1]) * 1e6).round() as i64,
            (f64::from(p[2]) * 1e6).round() as i64,
        ];
        let rep = *key_to_rep.entry(key).or_insert(idx);
        vertex_to_rep.push(rep);
    }

    let mut edges: Vec<(usize, usize)> = Vec::with_capacity(pairs.len());
    let mut adj: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    let mut in_deg: BTreeMap<usize, usize> = BTreeMap::new();
    let mut out_deg: BTreeMap<usize, usize> = BTreeMap::new();

    for &(a, b) in pairs {
        let ra = vertex_to_rep[a];
        let rb = vertex_to_rep[b];
        if ra == rb {
            continue;
        }
        let ei = edges.len();
        edges.push((ra, rb));
        adj.entry(ra).or_default().push(ei);
        adj.entry(rb).or_default().push(ei);
        *out_deg.entry(ra).or_default() += 1;
        *in_deg.entry(rb).or_default() += 1;
    }

    let mut used = vec![false; edges.len()];
    let mut chains: Vec<(Vec<usize>, bool)> = Vec::new();

    // First pass: trace directed roots (in-degree == 0, out-degree == 1).
    let directed_roots: Vec<usize> = adj
        .keys()
        .copied()
        .filter(|v| in_deg.get(v).copied().unwrap_or(0) == 0 && out_deg.get(v).copied().unwrap_or(0) == 1)
        .collect();

    for start in directed_roots {
        trace_from_vertex(start, &edges, &adj, &mut used, false, &mut chains);
    }

    // Second pass: trace remaining degree != 2 endpoints (undirected starts or branch points).
    let endpoints: Vec<usize> = adj
        .iter()
        .filter(|(_, es)| es.len() != 2)
        .map(|(&v, _)| v)
        .collect();
    for start in endpoints {
        trace_from_vertex(start, &edges, &adj, &mut used, true, &mut chains);
    }

    // Third pass: trace any closed cycles remaining.
    for ei in 0..edges.len() {
        if !used[ei] {
            let start = edges[ei].0;
            trace_from_vertex(start, &edges, &adj, &mut used, true, &mut chains);
        }
    }

    chains
}

fn trace_from_vertex(
    start: usize,
    edges: &[(usize, usize)],
    adj: &BTreeMap<usize, Vec<usize>>,
    used: &mut [bool],
    undirected: bool,
    out: &mut Vec<(Vec<usize>, bool)>,
) {
    let Some(incident) = adj.get(&start) else {
        return;
    };
    for &first_edge in incident {
        if used[first_edge] {
            continue;
        }
        used[first_edge] = true;
        let (ea, eb) = edges[first_edge];
        let mut curr = if ea == start { eb } else { ea };
        let mut chain = vec![start, curr];
        let mut flipped = !undirected && ea != start;

        while let Some(next_edges) = adj.get(&curr) {
            // Stop at branch vertices (degree > 2) so branches never merge ambiguously.
            if next_edges.len() != 2 {
                break;
            }
            let Some(&next_edge) = next_edges.iter().find(|&&e| !used[e]) else {
                break;
            };
            used[next_edge] = true;
            let (na, nb) = edges[next_edge];
            if !undirected && na != curr {
                flipped = true;
            }
            curr = if na == curr { nb } else { na };
            chain.push(curr);
            if curr == start {
                break;
            }
        }
        out.push((chain, undirected || flipped));
    }
}

/// Per-vertex skinning joint indices and blend weights extracted from a binding mesh primitive.
type VertexSkin = (Option<Vec<[u16; 4]>>, Option<Vec<[f32; 4]>>);

fn read_vertex_skin<'a, 's, F>(
    reader: &gltf::mesh::Reader<'a, 's, F>,
    vertex_count: usize,
    layout: Option<&crate::gltf_anim::SkinJointLayout>,
) -> VertexSkin
where
    F: Clone + Fn(gltf::Buffer<'a>) -> Option<&'s [u8]>,
{
    let Some(j_iter) = reader.read_joints(0) else {
        return (None, None);
    };
    let Some(w_iter) = reader.read_weights(0) else {
        return (None, None);
    };
    let raw_j: Vec<[u16; 4]> = j_iter.into_u16().collect();
    let raw_w: Vec<[f32; 4]> = w_iter.into_f32().collect();
    if raw_j.len() != vertex_count || raw_w.len() != vertex_count {
        return (None, None);
    }
    let mapped_j = if let Some(layout) = layout {
        raw_j
            .into_iter()
            .map(|j| {
                j.map(|idx| {
                    layout
                        .slot_to_joint
                        .get(idx as usize)
                        .copied()
                        .and_then(|v| u16::try_from(v).ok())
                        .unwrap_or(0)
                })
            })
            .collect()
    } else {
        raw_j
    };
    (Some(mapped_j), Some(raw_w))
}

fn extract_binding_triangles(
    primitive: &gltf::mesh::Primitive<'_>,
    buffers: &[Vec<u8>],
    bake_xf: &Mat4,
    skin_layout: Option<&crate::gltf_anim::SkinJointLayout>,
    submesh: u32,
    out: &mut Vec<BindingTriangleData>,
) -> (u32, bool) {
    let reader = primitive.reader(|buf| buffers.get(buf.index()).map(Vec::as_slice));
    let Some(pos_iter) = reader.read_positions() else {
        return (0, false);
    };
    let positions: Vec<[f32; 3]> = pos_iter.map(|p| transform_pt(bake_xf, p)).collect();
    if positions.len() < 3 {
        return (0, false);
    }
    let uvs: Option<Vec<[f32; 2]>> = reader
        .read_tex_coords(0)
        .map(|tc| tc.into_f32().collect::<Vec<_>>())
        .filter(|v| v.len() == positions.len());
    let (joints, weights) = read_vertex_skin(&reader, positions.len(), skin_layout);
    let skinned = joints.is_some() && weights.is_some();

    let indices: Vec<u32> = match reader.read_indices() {
        Some(idx) => idx.into_u32().collect(),
        None => (0..positions.len() as u32).collect(),
    };

    let mut added = 0u32;
    for (tri_idx, &[i0, i1, i2]) in indices.as_chunks::<3>().0.iter().enumerate() {
        let (a, b, c) = (i0 as usize, i1 as usize, i2 as usize);
        if a >= positions.len() || b >= positions.len() || c >= positions.len() {
            continue;
        }
        let verts = [positions[a], positions[b], positions[c]];
        if !verts.iter().flatten().all(|v| v.is_finite()) {
            continue;
        }
        let tri_uvs = uvs.as_ref().map(|u| [u[a], u[b], u[c]]);
        let tri_joints = joints.as_ref().map(|j| [j[a], j[b], j[c]]);
        let tri_weights = weights.as_ref().map(|w| [w[a], w[b], w[c]]);
        out.push(BindingTriangleData {
            geom: GroomBindingMeshTriangle {
                submesh,
                triangle_id: tri_idx as u32,
                vertices: verts,
            },
            uvs: tri_uvs,
            joints: tri_joints,
            weights: tri_weights,
        });
        added = added.saturating_add(1);
    }
    (added, skinned)
}

fn tapered_widths(points: &[[f32; 3]], root_w: f32, tip_w: f32) -> Vec<f32> {
    let n = points.len();
    if n == 0 {
        return Vec::new();
    }
    if n == 1 {
        return vec![root_w];
    }
    let mut cum = Vec::with_capacity(n);
    cum.push(0.0f32);
    let mut total = 0.0f32;
    for w in points.windows(2) {
        total += seg_len(w[0], w[1]);
        cum.push(total);
    }
    cum.into_iter()
        .enumerate()
        .map(|(i, dist)| {
            let t = if total > 0.0 {
                (dist / total).clamp(0.0, 1.0)
            } else {
                i as f32 / (n - 1) as f32
            };
            root_w + (tip_w - root_w) * t
        })
        .collect()
}

fn seg_len(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let dz = b[2] - a[2];
    (dx * dx + dy * dy + dz * dz).sqrt()
}

fn interp_uv(uvs: [[f32; 2]; 3], bary: [f32; 3]) -> [f32; 2] {
    [
        bary[0] * uvs[0][0] + bary[1] * uvs[1][0] + bary[2] * uvs[2][0],
        bary[0] * uvs[0][1] + bary[1] * uvs[1][1] + bary[2] * uvs[2][1],
    ]
}

/// Blends the 4-influence skin weights of a triangle's three vertices at barycentric point `bary`,
/// retaining the top four joint influences normalized to sum 1.
fn blend_triangle_skin(
    tri_joints: [[u16; 4]; 3],
    tri_weights: [[f32; 4]; 3],
    bary: [f32; 3],
) -> ([u16; 4], [f32; 4]) {
    let mut accum: BTreeMap<u16, f32> = BTreeMap::new();
    for corner in 0..3 {
        let bw = bary[corner];
        if bw <= 0.0 {
            continue;
        }
        for slot in 0..4 {
            let w = tri_weights[corner][slot] * bw;
            if w > 0.0 && w.is_finite() {
                *accum.entry(tri_joints[corner][slot]).or_default() += w;
            }
        }
    }
    let mut ranked: Vec<(u16, f32)> = accum.into_iter().collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked.truncate(4);
    let sum: f32 = ranked.iter().map(|(_, w)| *w).sum();
    let mut joints = [0u16; 4];
    let mut weights = [0.0f32; 4];
    if sum > 0.0 {
        for (i, (j, w)) in ranked.into_iter().enumerate() {
            joints[i] = j;
            weights[i] = w / sum;
        }
    } else {
        weights[0] = 1.0;
    }
    (joints, weights)
}

/// Writes `bytes` to `dest` atomically via a unique sibling temp file and rename.
fn write_atomic(dest: &Path, bytes: &[u8]) -> Result<(), String> {
    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create directory {}: {e}", parent.display()))?;
    }
    let stem = dest.file_name().and_then(|n| n.to_str()).unwrap_or("groom");
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = dest.with_file_name(format!(".{stem}.{}.{seq}.tmp", std::process::id()));
    std::fs::write(&tmp, bytes).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    if let Err(e) = std::fs::rename(&tmp, dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot rename temp file to {}: {e}", dest.display()));
    }
    Ok(())
}

/// Host implementation of the `hair.groom_import` agent method (installed into
/// `regia_agent::groom::GroomImportHook` by desktop hosts linking `regia_asset_pipeline`).
///
/// # Errors
/// Returns `(error_code, message)` using the documented `groom_*` protocol codes.
pub fn agent_groom_import(project_root: &Path, params: &Value) -> Result<Value, (&'static str, String)> {
    let source_rel = params
        .get("source")
        .and_then(Value::as_str)
        .ok_or(("groom_invalid", "`source` is required".to_string()))?;
    let output_rel = params
        .get("output")
        .and_then(Value::as_str)
        .ok_or(("groom_invalid", "`output` is required".to_string()))?;

    let forward = match params.get("forward").and_then(Value::as_str) {
        None | Some("convert") => Forward::Convert,
        Some("keep") => Forward::Keep,
        Some(other) => {
            return Err((
                "groom_invalid",
                format!("`forward` must be \"convert\" or \"keep\", got {other:?}"),
            ));
        }
    };

    let mut options = GuideReadOptions {
        forward,
        ..GuideReadOptions::default()
    };
    if let Some(scale) = params.get("scale").and_then(Value::as_f64) {
        options.scale = scale as f32;
    }
    if let Some(w) = params.get("root_width_m").and_then(Value::as_f64) {
        options.default_root_width_m = w as f32;
    }
    if let Some(w) = params.get("tip_width_m").and_then(Value::as_f64) {
        options.default_tip_width_m = w as f32;
    }
    if let Some(group) = params.get("group").and_then(Value::as_str)
        && !group.is_empty()
    {
        options.group_filter = Some(group.to_string());
    }

    let mut interpolation = GroomInterpolation::default();
    if let Some(v) = params.get("strands_per_guide").and_then(Value::as_u64) {
        interpolation.strands_per_guide = v.min(u64::from(u32::MAX)) as u32;
    }
    if let Some(v) = params.get("clumping").and_then(Value::as_f64) {
        interpolation.clumping = v as f32;
    }
    if let Some(v) = params.get("seed").and_then(Value::as_u64) {
        interpolation.seed = v;
    }
    if let Some(v) = params.get("root_radius_m").and_then(Value::as_f64) {
        interpolation.root_radius_m = v as f32;
    }

    let mut shading = GroomShading::default();
    if let Some(v) = params.get("melanin").and_then(Value::as_f64) {
        shading.melanin = v as f32;
    }
    if let Some(v) = params.get("red_melanin").and_then(Value::as_f64) {
        shading.red_melanin = v as f32;
    }
    if let Some(v) = params.get("roughness").and_then(Value::as_f64) {
        shading.roughness = v as f32;
    }
    if let Some(v) = params.get("azimuthal_roughness").and_then(Value::as_f64) {
        shading.azimuthal_roughness = v as f32;
    }
    if let Some(v) = params.get("cuticle_tilt").and_then(Value::as_f64) {
        shading.cuticle_tilt = v as f32;
    }
    if let Some(v) = params.get("per_strand_variation").and_then(Value::as_f64) {
        shading.per_strand_variation = v as f32;
    }
    if let Some(rgb) = parse_rgb(params.get("root_color")) {
        shading.root_color = rgb;
    }
    if let Some(rgb) = parse_rgb(params.get("tip_color")) {
        shading.tip_color = rgb;
    }

    let explicit_binding_mesh = params
        .get("binding_mesh")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            Path::new(output_rel)
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".groom.ron"))
                .map(str::to_string)
        });

    let source_path = project_root.join(source_rel);
    let (mut groom, imported) = import_groom_from_gltf_path(
        &source_path,
        explicit_binding_mesh.clone(),
        name,
        &options,
        interpolation,
        shading,
    )
    .map_err(|e| (e.code(), e.to_string()))?;

    if explicit_binding_mesh.is_none() && imported.binding_mesh.is_some() {
        groom.binding_mesh = Some(source_rel.to_string());
    }
    let ron_text = groom.to_ron().map_err(|e| (e.code(), e.to_string()))?;

    let dry_run = params.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
    if !dry_run {
        let dest_path = project_root.join(output_rel);
        write_atomic(&dest_path, ron_text.as_bytes()).map_err(|e| ("groom_io", e))?;
    }

    let summary = groom.summary();
    let max_bind_distance_m = imported
        .guides
        .iter()
        .filter_map(|g| g.root_bind_distance_m)
        .fold(None::<f32>, |acc, d| Some(acc.map_or(d, |a| a.max(d))));

    Ok(json!({
        "source": source_rel,
        "output": output_rel,
        "written": !dry_run,
        "source_mode": imported.source_mode.name(),
        "format_version": summary.format_version,
        "name": summary.name,
        "binding_mesh": summary.binding_mesh,
        "guide_count": summary.guide_count,
        "total_points": summary.total_points,
        "bound_guide_count": summary.bound_guide_count,
        "max_bind_distance_m": max_bind_distance_m,
        "total_strands": summary.total_strands,
        "groups": summary.groups,
        "bounds_min": summary.bounds_min,
        "bounds_max": summary.bounds_max,
        "interpolation": groom.interpolation,
        "shading": groom.shading,
        "warnings": imported.warnings,
    }))
}

fn parse_rgb(value: Option<&Value>) -> Option<[f32; 3]> {
    let arr = value?.as_array()?;
    if arr.len() != 3 {
        return None;
    }
    Some([
        arr[0].as_f64()? as f32,
        arr[1].as_f64()? as f32,
        arr[2].as_f64()? as f32,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_chain_reconstruction_handles_directed_and_unindexed_segments() {
        let positions = vec![
            [0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.0, 1.0, 0.0], // duplicate of vertex 1
            [0.0, 2.0, 0.0],
        ];
        let chains = reconstruct_line_chains(&[(0, 1), (2, 3)], &positions);
        assert_eq!(chains.len(), 1);
        assert_eq!(chains[0].0, vec![0, 1, 3]);
        assert!(!chains[0].1, "directed chain preserves root-to-tip orientation");
    }

    #[test]
    fn triangle_skin_blending_normalizes_top_four_influences() {
        let joints = [[0, 1, 2, 3], [1, 2, 4, 5], [0, 4, 5, 6]];
        let weights = [[0.5, 0.3, 0.2, 0.0], [0.6, 0.2, 0.2, 0.0], [0.5, 0.3, 0.2, 0.0]];
        let (bj, bw) = blend_triangle_skin(joints, weights, [0.5, 0.25, 0.25]);
        let sum: f32 = bw.iter().sum();
        assert!((sum - 1.0).abs() < 1e-5, "weights sum to 1, got {sum}");
        assert!(bj[0] == 0 || bj[0] == 1);
    }
}
