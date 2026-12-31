// SPDX-License-Identifier: MPL-2.0
//! USD scene exchange (ADR-15569): write a binary crate and read meshes, transforms,
//! UsdPreviewSurface materials, UsdSkel and time samples back.
//!
//! Attribute names follow the public schema pages (UsdGeomMesh, UsdGeomXformOp, UsdShade
//! Material, UsdPreviewSurface, UsdSkelSkeleton, UsdSkelAnimation). The `openusd` crate is
//! called; none of its source is copied. MaterialX `standard_surface` is handed to the
//! existing MaterialX importer. `openusd-mtlx` 0.9.0 is not a published crate, so it is
//! not a dependency.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Cursor;

use openusd::{gf, sdf, tf, usd, vt};
use regia_animation::MorphNode;
use regia_animation::clip::{AnimationClip, JointTrack, TrackCurve};
use regia_animation::node_tracks::{
    NODE_TRACKS_VERSION, NodeAnimation, NodeCurve, NodeInterpolation, NodeTrack,
};
use regia_animation::skeleton::{LocalBind, Skeleton};
use regia_core::math::{Mat4, Quat, Vec3};
use regia_matgraph::MaterialGraph;

use super::{UsdError, UsdImportSettings, UsdSource};
use crate::materialx_import::{MaterialXSettings, import_materialx_str};

/// Absolute tolerance for a round trip through a binary crate.
pub const USD_EXCHANGE_TOLERANCE: f32 = 1.0e-4;

/// One mesh in the exchange scene.
#[derive(Clone, Debug, PartialEq)]
pub struct UsdMesh {
    /// Prim name (the last component of the composed path).
    pub name: String,
    /// Vertex positions in meters, +Y up.
    pub points: Vec<[f32; 3]>,
    /// Corner count of each face.
    pub face_vertex_counts: Vec<i32>,
    /// Corner indices into [`Self::points`].
    pub face_vertex_indices: Vec<i32>,
    /// Bound preview-surface name, when the mesh has `material:binding`.
    pub material: Option<String>,
}

/// A UsdPreviewSurface reduced to the four values the exchange writes.
#[derive(Clone, Debug, PartialEq)]
pub struct UsdPreviewMaterial {
    /// Material prim name.
    pub name: String,
    /// `inputs:diffuseColor`.
    pub diffuse_color: [f32; 3],
    /// `inputs:metallic`.
    pub metallic: f32,
    /// `inputs:roughness`.
    pub roughness: f32,
    /// `inputs:opacity`.
    pub opacity: f32,
}

/// One translate sample, in seconds (`timeCodesPerSecond` of the exchange stage is 1).
#[derive(Clone, Debug, PartialEq)]
pub struct UsdTranslateSample {
    /// Sample time in seconds.
    pub time: f32,
    /// `xformOp:translate` at that time.
    pub translation: [f32; 3],
}

/// An xform whose translate is a default, time samples, or both.
#[derive(Clone, Debug, PartialEq)]
pub struct UsdXform {
    /// Prim name.
    pub name: String,
    /// Parent xform name, when that parent is also in [`UsdExchange::xforms`].
    pub parent: Option<String>,
    /// Default translate. Samples, when present, are what a round trip compares.
    pub translation: [f32; 3],
    /// Authored translate samples, in increasing time.
    pub samples: Vec<UsdTranslateSample>,
}

/// One joint of a UsdSkel skeleton. Rest pose is a pure translation so the matrix
/// round trip stays exact.
#[derive(Clone, Debug, PartialEq)]
pub struct UsdJoint {
    /// Joint token, with `/` between a joint and its parent (`root/tip`).
    pub name: String,
    /// Local rest translation in meters.
    pub rest_translation: [f32; 3],
}

/// One skel-animation translate sample, one vector per joint, joint order.
#[derive(Clone, Debug, PartialEq)]
pub struct UsdSkelSample {
    /// Sample time in seconds.
    pub time: f32,
    /// `translations` at that time, one vector per joint.
    pub translations: Vec<[f32; 3]>,
}

/// A skeleton plus its skel-animation translate samples.
#[derive(Clone, Debug, PartialEq)]
pub struct UsdSkeletonPrim {
    /// Skeleton prim name.
    pub name: String,
    /// Joints in parent-before-child order.
    pub joints: Vec<UsdJoint>,
    /// Translate samples of the skel animation. Empty when the pose is static.
    pub samples: Vec<UsdSkelSample>,
}

/// Joint indices and weights for one mesh.
#[derive(Clone, Debug, PartialEq)]
pub struct UsdSkin {
    /// Mesh prim name the weights belong to.
    pub mesh: String,
    /// Influences per corner of the weight arrays (`elementSize`).
    pub element_size: i32,
    /// `primvars:skel:jointIndices`.
    pub joint_indices: Vec<i32>,
    /// `primvars:skel:jointWeights`.
    pub joint_weights: Vec<f32>,
}

/// A MaterialX shader found on the stage.
#[derive(Clone, Debug, PartialEq)]
pub struct UsdMaterialXShader {
    /// Shader prim name.
    pub name: String,
    /// `info:id` token.
    pub info_id: String,
    /// `base_color`, or `diffuseColor` when the id is a standard surface.
    pub base_color: Option<[f32; 3]>,
    /// `metalness` or `metallic`.
    pub metalness: Option<f32>,
    /// `specular_roughness` or `roughness`.
    pub roughness: Option<f32>,
    /// `opacity`.
    pub opacity: Option<f32>,
}

/// The scene both the crate writer and the exchange reader share.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsdExchange {
    /// Meshes.
    pub meshes: Vec<UsdMesh>,
    /// Preview-surface materials.
    pub materials: Vec<UsdPreviewMaterial>,
    /// Transform prims.
    pub xforms: Vec<UsdXform>,
    /// Skeletons.
    pub skeletons: Vec<UsdSkeletonPrim>,
    /// Skin bindings.
    pub skins: Vec<UsdSkin>,
    /// MaterialX shaders (mapped and unmapped).
    pub materialx: Vec<UsdMaterialXShader>,
}

/// What [`import_usd_exchange`] produced beside the scene itself.
#[derive(Clone, Debug)]
pub struct UsdExchangeReport {
    /// Meshes, materials, transforms, skeletons, skins and MaterialX shaders.
    pub scene: UsdExchange,
    /// The first skeleton as a [`Skeleton`], when the stage has one.
    pub skeleton: Option<Skeleton>,
    /// Skel-animation translate samples of that skeleton, when any are authored.
    pub clip: Option<AnimationClip>,
    /// Xform translate samples as a node-track clip.
    pub node_animation: Option<NodeAnimation>,
    /// Material graphs built from `standard_surface` shaders.
    pub material_graphs: Vec<MaterialGraph>,
    /// MaterialX `info:id` values and node names that were not mapped.
    pub unmapped_mtlx: Vec<String>,
}

/// Writes `scene` as a binary crate (`.usdc`).
///
/// The stage is meters, +Y up, one time code per second. Meshes, translate ops,
/// UsdPreviewSurface materials, a skeleton with pure-translation rest matrices, skin
/// weights and skel-animation translate samples are authored, then the root layer is
/// written with the crate writer.
///
/// # Errors
///
/// [`UsdError::Settings`] for a joint list that is not parent-before-child, a skin whose
/// arrays disagree, or a non-finite value. [`UsdError::Limit`] when a mesh exceeds the
/// default vertex cap. [`UsdError::Export`] when authoring or the crate writer fails.
pub fn export_usdc(scene: &UsdExchange) -> Result<Vec<u8>, UsdError> {
    let _span = tracing::info_span!("usd_export_usdc").entered();
    let limits = super::UsdLimits::default();
    for mesh in &scene.meshes {
        if mesh.points.len() > limits.max_vertices {
            return Err(UsdError::Limit(format!(
                "mesh {} has more than {} vertices",
                mesh.name, limits.max_vertices
            )));
        }
    }
    scene.check_finite()?;
    let stage = usd::Stage::builder()
        .in_memory("exchange.usda")
        .map_err(export_err)?;
    exp(stage.define_typed_prim("/World", "Xform"))?;
    exp(stage.set_default_prim("World"))?;
    let (start, end) = scene.time_range();
    exp(stage.set_start_time_code(start))?;
    exp(stage.set_end_time_code(end))?;
    exp(stage.set_time_codes_per_second(1.0))?;
    exp(stage.set_frames_per_second(1.0))?;
    exp(stage.set_stage_metadata("metersPerUnit", 1.0_f64))?;
    exp(stage.set_stage_metadata("upAxis", vt::Value::Token(tf::Token::new("Y"))))?;

    let mut used = BTreeMap::<String, usize>::new();
    exp(stage.define_typed_prim("/World/Looks", "Scope"))?;
    for material in &scene.materials {
        let name = alloc_name(&mut used, &prim_token(&material.name));
        author_preview(&stage, &name, material)?;
    }
    for shader in &scene.materialx {
        let name = alloc_name(&mut used, &prim_token(&shader.name));
        author_mtlx(&stage, &name, shader)?;
    }
    for xform in &scene.xforms {
        let name = alloc_name(&mut used, &prim_token(&xform.name));
        author_xform(&stage, &name, xform)?;
    }
    for (index, skel) in scene.skeletons.iter().enumerate() {
        author_skeleton(&stage, index, skel)?;
    }
    for mesh in &scene.meshes {
        let name = alloc_name(&mut used, &prim_token(&mesh.name));
        author_mesh(&stage, &name, mesh, scene)?;
    }

    let root = stage.root_layer();
    let guard = root.try_borrow().map_err(export_err)?;
    let mut cursor = Cursor::new(Vec::new());
    openusd::usdc::CrateWriter::write(guard.data(), &mut cursor).map_err(export_err)?;
    Ok(cursor.into_inner())
}

/// Reads a USD source into the exchange scene, plus skeleton, clip and material-graph assets.
///
/// # Errors
///
/// The same [`UsdError`] values as a glTF conversion: unreadable or oversized input, a parse
/// or composition failure, a reference cycle or over-deep chain, or a count limit. A stage
/// with no mesh is still a successful exchange import.
pub fn import_usd_exchange(
    source: UsdSource<'_>,
    settings: &UsdImportSettings,
) -> Result<UsdExchangeReport, UsdError> {
    let _span = tracing::info_span!("usd_import_exchange").entered();
    let (_, report) = super::read_layers(source, settings, |set| {
        let stage = usd::Stage::builder()
            .resolver(set.resolver())
            .open(&set.root_id)
            .map_err(|e| UsdError::Parse(e.to_string()))?;
        for diagnostic in stage.composition_errors() {
            if matches!(diagnostic, openusd::pcp::CompositionDiagnostic::ArcCycle(_)) {
                return Err(UsdError::ReferenceCycle(diagnostic.to_string()));
            }
        }
        read_stage(&stage, settings)
    })?;
    Ok(report)
}

fn export_err(err: impl std::fmt::Display) -> UsdError {
    UsdError::Export(err.to_string())
}

fn exp<T, E: std::fmt::Display>(result: Result<T, E>) -> Result<T, UsdError> {
    result.map_err(export_err)
}

fn prim_token(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() || out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert(0, 'N');
    }
    out
}

fn alloc_name(used: &mut BTreeMap<String, usize>, base: &str) -> String {
    let n = used.entry(base.to_string()).or_insert(0);
    *n += 1;
    if *n == 1 {
        base.to_string()
    } else {
        format!("{base}_{n}")
    }
}

fn vec3f(v: [f32; 3]) -> vt::Value {
    vt::Value::Vec3f(gf::Vec3f::from(v))
}

fn set_vec3(stage: &usd::Stage, path: &str, value: [f32; 3]) -> Result<(), UsdError> {
    exp(exp(stage.create_attribute(path, "float3"))?.set(vec3f(value)))?;
    Ok(())
}

fn set_float(stage: &usd::Stage, path: &str, value: f32) -> Result<(), UsdError> {
    exp(exp(stage.create_attribute(path, "float"))?.set(vt::Value::Float(value)))?;
    Ok(())
}

fn author_preview(stage: &usd::Stage, name: &str, material: &UsdPreviewMaterial) -> Result<(), UsdError> {
    let mat = format!("/World/Looks/{name}");
    let shader = format!("{mat}/Surf");
    exp(stage.define_typed_prim(&mat, "Material"))?;
    exp(stage.define_typed_prim(&shader, "Shader"))?;
    exp(exp(stage.create_attribute(format!("{shader}.info:id"), "token"))?
        .set(vt::Value::Token(tf::Token::new("UsdPreviewSurface"))))?;
    set_color(
        stage,
        &format!("{shader}.inputs:diffuseColor"),
        material.diffuse_color,
    )?;
    set_float(stage, &format!("{shader}.inputs:metallic"), material.metallic)?;
    set_float(stage, &format!("{shader}.inputs:roughness"), material.roughness)?;
    set_float(stage, &format!("{shader}.inputs:opacity"), material.opacity)?;
    exp(stage.create_attribute(format!("{shader}.outputs:surface"), "token"))?;
    exp(
        exp(stage.create_attribute(format!("{mat}.outputs:surface"), "token"))?
            .set_connections([format!("{shader}.outputs:surface")]),
    )?;
    Ok(())
}

fn set_color(stage: &usd::Stage, path: &str, value: [f32; 3]) -> Result<(), UsdError> {
    exp(exp(stage.create_attribute(path, "color3f"))?.set(vec3f(value)))?;
    Ok(())
}

fn author_mtlx(stage: &usd::Stage, name: &str, shader: &UsdMaterialXShader) -> Result<(), UsdError> {
    let path = format!("/World/Looks/{name}");
    exp(stage.define_typed_prim(&path, "Shader"))?;
    exp(exp(stage.create_attribute(format!("{path}.info:id"), "token"))?
        .set(vt::Value::Token(tf::Token::from(shader.info_id.as_str()))))?;
    if let Some(color) = shader.base_color {
        set_color(stage, &format!("{path}.inputs:base_color"), color)?;
    }
    if let Some(v) = shader.metalness {
        set_float(stage, &format!("{path}.inputs:metalness"), v)?;
    }
    if let Some(v) = shader.roughness {
        set_float(stage, &format!("{path}.inputs:specular_roughness"), v)?;
    }
    if let Some(v) = shader.opacity {
        set_float(stage, &format!("{path}.inputs:opacity"), v)?;
    }
    Ok(())
}

fn author_xform(stage: &usd::Stage, name: &str, xform: &UsdXform) -> Result<(), UsdError> {
    let path = format!("/World/{name}");
    exp(stage.define_typed_prim(&path, "Xform"))?;
    let attr_path = format!("{path}.xformOp:translate");
    if xform.samples.is_empty() {
        set_vec3(stage, &attr_path, xform.translation)?;
    } else {
        let mut attr = exp(stage.create_attribute(&attr_path, "float3"))?;
        for sample in &xform.samples {
            attr = exp(attr.set_at(
                vec3f(sample.translation),
                Some(usd::TimeCode::new(f64::from(sample.time))),
            ))?;
        }
    }
    exp(
        exp(stage.create_attribute(format!("{path}.xformOpOrder"), "token[]"))?
            .set(vt::Value::TokenVec(vec![tf::Token::new("xformOp:translate")])),
    )?;
    Ok(())
}

fn author_skeleton(stage: &usd::Stage, index: usize, skel: &UsdSkeletonPrim) -> Result<(), UsdError> {
    let root = if index == 0 {
        "/World/Rig".to_string()
    } else {
        format!("/World/Rig_{}", index + 1)
    };
    let skel_path = format!("{root}/Skel");
    let anim_path = format!("{root}/Anim");
    exp(stage.define_typed_prim(&root, "SkelRoot"))?;
    exp(stage.define_typed_prim(&skel_path, "Skeleton"))?;
    exp(stage.define_typed_prim(&anim_path, "SkelAnimation"))?;
    let names: Vec<String> = skel.joints.iter().map(|j| j.name.clone()).collect();
    let tokens = vt::Value::TokenVec(names.iter().map(|n| tf::Token::from(n.as_str())).collect());
    exp(exp(stage.create_attribute(format!("{skel_path}.joints"), "token[]"))?.set(tokens.clone()))?;
    exp(exp(stage.create_attribute(format!("{anim_path}.joints"), "token[]"))?.set(tokens))?;
    let mut local = Vec::with_capacity(skel.joints.len());
    let mut world = Vec::with_capacity(skel.joints.len());
    for (i, joint) in skel.joints.iter().enumerate() {
        let parent = joint_parent(&names, i)?;
        let matrix = Mat4::from_translation(Vec3::from(joint.rest_translation));
        let world_m = match parent {
            Some(p) => world[p] * matrix,
            None => matrix,
        };
        local.push(mat4d(matrix));
        world.push(world_m);
    }
    let bind: Vec<gf::Mat4d> = world.iter().copied().map(mat4d).collect();
    exp(
        exp(stage.create_attribute(format!("{skel_path}.restTransforms"), "matrix4d[]"))?
            .set(vt::Value::Matrix4dVec(local)),
    )?;
    exp(
        exp(stage.create_attribute(format!("{skel_path}.bindTransforms"), "matrix4d[]"))?
            .set(vt::Value::Matrix4dVec(bind)),
    )?;
    if !skel.samples.is_empty() {
        let mut attr = exp(stage.create_attribute(format!("{anim_path}.translations"), "float3[]"))?;
        for sample in &skel.samples {
            if sample.translations.len() != skel.joints.len() {
                return Err(UsdError::Settings(format!(
                    "skel sample at {} has {} translations for {} joints",
                    sample.time,
                    sample.translations.len(),
                    skel.joints.len()
                )));
            }
            let row: Vec<gf::Vec3f> = sample.translations.iter().copied().map(gf::Vec3f::from).collect();
            attr = exp(attr.set_at(
                vt::Value::Vec3fVec(row),
                Some(usd::TimeCode::new(f64::from(sample.time))),
            ))?;
        }
    }
    Ok(())
}

fn author_mesh(stage: &usd::Stage, name: &str, mesh: &UsdMesh, scene: &UsdExchange) -> Result<(), UsdError> {
    let skinned = scene.skins.iter().any(|s| s.mesh == mesh.name);
    let path = if skinned {
        format!("/World/Rig/{name}")
    } else {
        format!("/World/{name}")
    };
    exp(stage.define_typed_prim(&path, "Mesh"))?;
    let points: Vec<gf::Vec3f> = mesh.points.iter().copied().map(gf::Vec3f::from).collect();
    exp(
        exp(stage.create_attribute(format!("{path}.points"), "point3f[]"))?.set(vt::Value::Vec3fVec(points)),
    )?;
    exp(
        exp(stage.create_attribute(format!("{path}.faceVertexCounts"), "int[]"))?
            .set(vt::Value::IntVec(mesh.face_vertex_counts.clone())),
    )?;
    exp(
        exp(stage.create_attribute(format!("{path}.faceVertexIndices"), "int[]"))?
            .set(vt::Value::IntVec(mesh.face_vertex_indices.clone())),
    )?;
    if let Some(material) = &mesh.material {
        let target = format!("/World/Looks/{}", prim_token(material));
        exp(exp(stage.create_relationship(format!("{path}.material:binding")))?.set_targets([target]))?;
    }
    if let Some(skin) = scene.skins.iter().find(|s| s.mesh == mesh.name) {
        if skin.element_size <= 0 {
            return Err(UsdError::Settings("skin element_size must be positive".into()));
        }
        let size = skin.element_size as usize;
        if !skin.joint_indices.len().is_multiple_of(size)
            || skin.joint_indices.len() != skin.joint_weights.len()
        {
            return Err(UsdError::Settings(format!(
                "skin on {} has {} indices and {} weights with element size {}",
                mesh.name,
                skin.joint_indices.len(),
                skin.joint_weights.len(),
                skin.element_size
            )));
        }
        let indices = exp(exp(
            stage.create_attribute(format!("{path}.primvars:skel:jointIndices"), "int[]")
        )?
        .set(vt::Value::IntVec(skin.joint_indices.clone())))?;
        exp(indices.set_metadata("elementSize", vt::Value::Int(skin.element_size)))?;
        let weights = exp(exp(
            stage.create_attribute(format!("{path}.primvars:skel:jointWeights"), "float[]")
        )?
        .set(vt::Value::FloatVec(skin.joint_weights.clone())))?;
        exp(weights.set_metadata("elementSize", vt::Value::Int(skin.element_size)))?;
        exp(
            exp(stage.create_relationship(format!("{path}.skel:skeleton")))?.set_targets(["/World/Rig/Skel"])
        )?;
        exp(
            exp(stage.create_relationship(format!("{path}.skel:animationSource")))?
                .set_targets(["/World/Rig/Anim"]),
        )?;
    }
    Ok(())
}

fn joint_parent(names: &[String], index: usize) -> Result<Option<usize>, UsdError> {
    let Some((parent, _)) = names[index].rsplit_once('/') else {
        return Ok(None);
    };
    match names.iter().position(|n| n == parent) {
        Some(found) if found < index => Ok(Some(found)),
        Some(_) => Err(UsdError::Settings(format!(
            "joint {} lists a parent that does not come earlier",
            names[index]
        ))),
        None => Err(UsdError::Settings(format!(
            "joint {} names a parent {parent} that is not a joint",
            names[index]
        ))),
    }
}

fn mat4d(matrix: Mat4) -> gf::Mat4d {
    gf::Mat4d(matrix.to_cols_array().map(f64::from))
}

impl UsdExchange {
    fn check_finite(&self) -> Result<(), UsdError> {
        let bad = |what: &str| UsdError::Settings(format!("{what} is not finite"));
        for mesh in &self.meshes {
            if mesh.points.iter().flatten().any(|c| !c.is_finite()) {
                return Err(bad(&mesh.name));
            }
        }
        for material in &self.materials {
            if !material.diffuse_color.iter().all(|c| c.is_finite())
                || !material.metallic.is_finite()
                || !material.roughness.is_finite()
                || !material.opacity.is_finite()
            {
                return Err(bad(&material.name));
            }
        }
        for xform in &self.xforms {
            if !xform.translation.iter().all(|c| c.is_finite())
                || xform
                    .samples
                    .iter()
                    .any(|s| !s.time.is_finite() || !s.translation.iter().all(|c| c.is_finite()))
            {
                return Err(bad(&xform.name));
            }
        }
        for skel in &self.skeletons {
            for joint in &skel.joints {
                if joint.rest_translation.iter().any(|v| !v.is_finite()) {
                    return Err(bad(&joint.name));
                }
            }
            for sample in &skel.samples {
                if !sample.time.is_finite() || sample.translations.iter().flatten().any(|v| !v.is_finite()) {
                    return Err(bad(&skel.name));
                }
            }
        }
        for skin in &self.skins {
            if skin.joint_weights.iter().any(|v| !v.is_finite()) {
                return Err(bad(&skin.mesh));
            }
        }
        for shader in &self.materialx {
            if shader.base_color.iter().flatten().any(|v| !v.is_finite())
                || [shader.metalness, shader.roughness, shader.opacity]
                    .into_iter()
                    .flatten()
                    .any(|v| !v.is_finite())
            {
                return Err(bad(&shader.name));
            }
        }
        Ok(())
    }

    fn time_range(&self) -> (f64, f64) {
        let mut times = Vec::new();
        for xform in &self.xforms {
            for sample in &xform.samples {
                times.push(f64::from(sample.time));
            }
        }
        for skel in &self.skeletons {
            for sample in &skel.samples {
                times.push(f64::from(sample.time));
            }
        }
        if times.is_empty() {
            (0.0, 1.0)
        } else {
            let start = times.iter().copied().fold(f64::INFINITY, f64::min);
            let end = times.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            (start, end.max(start))
        }
    }
}

fn read_stage(stage: &usd::Stage, settings: &UsdImportSettings) -> Result<UsdExchangeReport, UsdError> {
    let mut scene = UsdExchange::default();
    let mut skel_paths: Vec<(String, UsdSkeletonPrim)> = Vec::new();
    let mut anim_paths: Vec<(String, Vec<UsdSkelSample>, Vec<String>)> = Vec::new();
    let mut xform_paths: Vec<(String, String, UsdXform)> = Vec::new();
    let mut prims = 0usize;
    let limits = &settings.limits;
    let mut vertices = 0usize;
    let mut indices = 0usize;
    let roots = stage.root_prims().map_err(|e| UsdError::Parse(e.to_string()))?;
    let mut stack: Vec<_> = roots
        .iter()
        .rev()
        .filter_map(|name| sdf::Path::abs_root().append_path(name.as_str()).ok())
        .map(|path| (path, 1usize))
        .collect();
    while let Some((path, depth)) = stack.pop() {
        if depth > limits.max_hierarchy_depth {
            return Err(UsdError::Limit(format!(
                "prim hierarchy exceeds {} levels",
                limits.max_hierarchy_depth
            )));
        }
        prims += 1;
        if prims > settings.limits.max_prims {
            return Err(UsdError::Limit(format!(
                "more than {} prims",
                settings.limits.max_prims
            )));
        }
        let prim = stage
            .prim(path.clone())
            .map_err(|e| UsdError::Parse(e.to_string()))?;
        let kind = prim
            .type_name()
            .ok()
            .flatten()
            .map(|t| t.as_str().to_string())
            .unwrap_or_default();
        let name = prim.path().name().unwrap_or("").to_string();
        match kind.as_str() {
            "Mesh" => {
                if let Some(mesh) = read_mesh(&prim, &name) {
                    vertices = vertices.saturating_add(mesh.points.len());
                    indices = indices.saturating_add(mesh.face_vertex_indices.len());
                    if vertices > limits.max_vertices || indices > limits.max_indices {
                        return Err(UsdError::Limit(format!(
                            "mesh totals of {vertices} vertices and {indices} indices"
                        )));
                    }
                    if mesh
                        .face_vertex_counts
                        .iter()
                        .any(|&count| count as usize > limits.max_polygon_corners)
                    {
                        return Err(UsdError::Limit(format!(
                            "polygon exceeds {} corners",
                            limits.max_polygon_corners
                        )));
                    }
                    if let Some(skin) = read_skin(&prim, &name) {
                        scene.skins.push(skin);
                    }
                    scene.meshes.push(mesh);
                }
            }
            "Skeleton" => {
                if let Some(skel) = read_skeleton(&prim, &name) {
                    skel_paths.push((prim.path().as_str().to_string(), skel));
                }
            }
            "SkelAnimation" => {
                let (samples, joints) = read_skel_anim(&prim);
                anim_paths.push((prim.path().as_str().to_string(), samples, joints));
            }
            "Xform" | "SkelRoot" => {
                if let Some(xform) = read_xform(&prim, &name) {
                    let parent = prim
                        .path()
                        .parent()
                        .and_then(|p| p.name().map(str::to_string))
                        .unwrap_or_default();
                    xform_paths.push((prim.path().as_str().to_string(), parent, xform));
                }
            }
            "Shader" => {
                if let Some(shader) = read_shader(&prim, &name) {
                    scene.materialx.push(shader);
                }
                if let Some(material) = read_preview(&prim) {
                    scene.materials.push(material);
                }
            }
            _ => {}
        }
        let children = prim.children().map_err(|e| UsdError::Parse(e.to_string()))?;
        for child in children.into_iter().rev() {
            stack.push((child.path().clone(), depth + 1));
        }
    }
    attach_anim(&mut skel_paths, &anim_paths)?;
    for (_, skel) in skel_paths {
        scene.skeletons.push(skel);
    }
    let xform_names: HashSet<String> = xform_paths.iter().map(|(_, _, x)| x.name.clone()).collect();
    for (_, parent, mut xform) in xform_paths {
        if xform_names.contains(&parent) && parent != xform.name {
            xform.parent = Some(parent);
        }
        scene.xforms.push(xform);
    }
    let skeleton = scene.skeletons.first().map(skeleton_asset);
    if let Some(skel) = scene.skeletons.first() {
        let keys = skel.joints.len().saturating_mul(skel.samples.len());
        if keys > MAX_CLIP_KEYS {
            return Err(UsdError::Limit(format!(
                "{} joints and {} time samples are {keys} animation keys, more than {MAX_CLIP_KEYS}",
                skel.joints.len(),
                skel.samples.len()
            )));
        }
    }
    let clip = scene.skeletons.first().and_then(clip_asset);
    let node_animation = node_animation_of(&scene.xforms);
    let (material_graphs, mut unmapped_mtlx) = map_materialx(&scene.materialx);
    for shader in &scene.materialx {
        if !is_standard_surface(&shader.info_id) && !is_known_shade(&shader.info_id) {
            unmapped_mtlx.push(shader.info_id.clone());
        }
    }
    unmapped_mtlx.sort();
    unmapped_mtlx.dedup();
    Ok(UsdExchangeReport {
        scene,
        skeleton,
        clip,
        node_animation,
        material_graphs,
        unmapped_mtlx,
    })
}

/// Most animation keys (joints times time samples) the clip of one file holds: 145 minutes at
/// 30 Hz for 128 joints. The file itself may leave the samples empty, so its size is no bound.
const MAX_CLIP_KEYS: usize = 32 << 20;

/// Most joint translations the skeletons of one file hold together. Skeletons that share an
/// animation each get their own copy of its samples.
const MAX_SKELETON_TRANSLATIONS: usize = 128 << 20;

/// Gives each skeleton the samples of its animation.
///
/// # Errors
///
/// The copies hold more than [`MAX_SKELETON_TRANSLATIONS`] values.
fn attach_anim(
    skels: &mut [(String, UsdSkeletonPrim)],
    anims: &[(String, Vec<UsdSkelSample>, Vec<String>)],
) -> Result<(), UsdError> {
    if skels.len() == 1 && anims.len() == 1 {
        skels[0].1.samples = anims[0].1.clone();
        return Ok(());
    }
    // A sample without translations still costs its own size.
    let costs: Vec<usize> = anims
        .iter()
        .map(|(_, samples, _)| samples.iter().map(|s| s.translations.len() + 1).sum())
        .collect();
    let mut total = 0usize;
    for (path, skel) in skels.iter_mut() {
        let prefix = path.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
        if let Some(found) = anims.iter().position(|(anim, _, _)| anim.starts_with(prefix)) {
            total = total.saturating_add(costs[found]);
            if total > MAX_SKELETON_TRANSLATIONS {
                return Err(UsdError::Limit(format!(
                    "the skeletons hold more than {MAX_SKELETON_TRANSLATIONS} joint translations"
                )));
            }
            skel.samples.clone_from(&anims[found].1);
        }
    }
    Ok(())
}

fn attr_value(prim: &usd::Prim, name: &str) -> Option<vt::Value> {
    let attr = prim.attribute(name);
    if let Ok(Some(v)) = attr.get::<vt::Value>() {
        return Some(v);
    }
    let first = attr.time_sample_times().ok()?.first().copied()?;
    attr.get_at::<vt::Value>(usd::TimeCode::new(first)).ok().flatten()
}

fn f32_of(v: &vt::Value) -> Option<f32> {
    let out = match v {
        vt::Value::Float(f) => *f,
        vt::Value::Double(d) => *d as f32,
        vt::Value::Half(h) => h.to_f32(),
        vt::Value::Int(i) => *i as f32,
        _ => return None,
    };
    out.is_finite().then_some(out)
}

fn vec3_of(v: &vt::Value) -> Option<[f32; 3]> {
    let out = match v {
        vt::Value::Vec3f(a) => [a.x, a.y, a.z],
        vt::Value::Vec3d(a) => [a.x as f32, a.y as f32, a.z as f32],
        vt::Value::Vec3h(a) => [a.x.to_f32(), a.y.to_f32(), a.z.to_f32()],
        _ => return None,
    };
    out.iter().all(|c| c.is_finite()).then_some(out)
}

fn vec3s_of(v: &vt::Value) -> Option<Vec<[f32; 3]>> {
    let rows: Vec<[f32; 3]> = match v {
        vt::Value::Vec3fVec(a) => a.iter().map(|p| [p.x, p.y, p.z]).collect(),
        vt::Value::Vec3dVec(a) => a.iter().map(|p| [p.x as f32, p.y as f32, p.z as f32]).collect(),
        _ => return None,
    };
    rows.iter().flatten().all(|c| c.is_finite()).then_some(rows)
}

fn ints_of(v: &vt::Value) -> Option<Vec<i32>> {
    match v {
        vt::Value::IntVec(a) => Some(a.clone()),
        vt::Value::Int64Vec(a) => Some(a.iter().map(|i| *i as i32).collect()),
        _ => None,
    }
}

fn floats_of(v: &vt::Value) -> Option<Vec<f32>> {
    let rows: Vec<f32> = match v {
        vt::Value::FloatVec(a) => a.clone(),
        vt::Value::DoubleVec(a) => a.iter().map(|f| *f as f32).collect(),
        _ => return None,
    };
    rows.iter().all(|c| c.is_finite()).then_some(rows)
}

fn tokens_of(v: &vt::Value) -> Option<Vec<String>> {
    match v {
        vt::Value::TokenVec(t) => Some(t.iter().map(|t| t.as_str().to_string()).collect()),
        vt::Value::StringVec(s) => Some(s.clone()),
        _ => None,
    }
}

fn token_of(v: &vt::Value) -> Option<String> {
    match v {
        vt::Value::Token(t) => Some(t.as_str().to_string()),
        vt::Value::String(s) => Some(s.clone()),
        _ => None,
    }
}

fn samples_vec3(prim: &usd::Prim, name: &str) -> Vec<(f32, [f32; 3])> {
    let attr = prim.attribute(name);
    let Ok(times) = attr.time_sample_times() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for time in times {
        if let Ok(Some(v)) = attr.get_at::<vt::Value>(usd::TimeCode::new(time))
            && let Some(row) = vec3_of(&v)
        {
            out.push((time as f32, row));
        }
    }
    out
}

fn samples_vec3s(prim: &usd::Prim, name: &str) -> Vec<(f32, Vec<[f32; 3]>)> {
    let attr = prim.attribute(name);
    let Ok(times) = attr.time_sample_times() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for time in times {
        if let Ok(Some(v)) = attr.get_at::<vt::Value>(usd::TimeCode::new(time))
            && let Some(rows) = vec3s_of(&v)
        {
            out.push((time as f32, rows));
        }
    }
    out
}

fn read_mesh(prim: &usd::Prim, name: &str) -> Option<UsdMesh> {
    let points = vec3s_of(&attr_value(prim, "points")?)?;
    let face_vertex_counts = ints_of(&attr_value(prim, "faceVertexCounts")?)?;
    let face_vertex_indices = ints_of(&attr_value(prim, "faceVertexIndices")?)?;
    let material = prim
        .relationship("material:binding")
        .targets()
        .ok()
        .and_then(|t| t.first().cloned())
        .and_then(|p| p.name().map(str::to_string));
    Some(UsdMesh {
        name: name.to_string(),
        points,
        face_vertex_counts,
        face_vertex_indices,
        material,
    })
}

fn read_skin(prim: &usd::Prim, mesh: &str) -> Option<UsdSkin> {
    let joint_indices = ints_of(&attr_value(prim, "primvars:skel:jointIndices")?)?;
    let joint_weights = floats_of(&attr_value(prim, "primvars:skel:jointWeights")?)?;
    let element_size = prim
        .attribute("primvars:skel:jointIndices")
        .metadata::<i32>("elementSize")
        .ok()
        .flatten()
        .filter(|n| *n > 0)
        .unwrap_or(1);
    Some(UsdSkin {
        mesh: mesh.to_string(),
        element_size,
        joint_indices,
        joint_weights,
    })
}

fn read_skeleton(prim: &usd::Prim, name: &str) -> Option<UsdSkeletonPrim> {
    let names = tokens_of(&attr_value(prim, "joints")?)?;
    let rest = matrices_of(&attr_value(prim, "restTransforms")?);
    let mut joints = Vec::new();
    for (i, joint) in names.into_iter().enumerate() {
        let rest_translation = rest
            .get(i)
            .map(|m| trs_of(*m).translation.to_array())
            .unwrap_or([0.0, 0.0, 0.0]);
        joints.push(UsdJoint {
            name: joint,
            rest_translation,
        });
    }
    Some(UsdSkeletonPrim {
        name: name.to_string(),
        joints,
        samples: Vec::new(),
    })
}

fn read_skel_anim(prim: &usd::Prim) -> (Vec<UsdSkelSample>, Vec<String>) {
    let joints = attr_value(prim, "joints")
        .as_ref()
        .and_then(tokens_of)
        .unwrap_or_default();
    let samples = samples_vec3s(prim, "translations")
        .into_iter()
        .map(|(time, translations)| UsdSkelSample { time, translations })
        .collect();
    (samples, joints)
}

fn read_xform(prim: &usd::Prim, name: &str) -> Option<UsdXform> {
    let samples: Vec<UsdTranslateSample> = samples_vec3(prim, "xformOp:translate")
        .into_iter()
        .map(|(time, translation)| UsdTranslateSample { time, translation })
        .collect();
    let translation = if let Some(first) = samples.first() {
        first.translation
    } else {
        vec3_of(&attr_value(prim, "xformOp:translate")?)?
    };
    if samples.is_empty() && translation == [0.0, 0.0, 0.0] {
        return None;
    }
    Some(UsdXform {
        name: name.to_string(),
        parent: None,
        translation,
        samples,
    })
}

fn read_shader(prim: &usd::Prim, name: &str) -> Option<UsdMaterialXShader> {
    let info_id = token_of(&attr_value(prim, "info:id")?)?;
    if !info_id.contains("standard_surface") && is_known_shade(&info_id) {
        return None;
    }
    if info_id == "UsdPreviewSurface" {
        return None;
    }
    let base_color = attr_value(prim, "inputs:base_color")
        .as_ref()
        .and_then(vec3_of)
        .or_else(|| attr_value(prim, "inputs:diffuseColor").as_ref().and_then(vec3_of));
    let metalness = attr_value(prim, "inputs:metalness")
        .as_ref()
        .and_then(f32_of)
        .or_else(|| attr_value(prim, "inputs:metallic").as_ref().and_then(f32_of));
    let roughness = attr_value(prim, "inputs:specular_roughness")
        .as_ref()
        .and_then(f32_of)
        .or_else(|| attr_value(prim, "inputs:roughness").as_ref().and_then(f32_of));
    let opacity = attr_value(prim, "inputs:opacity").as_ref().and_then(f32_of);
    Some(UsdMaterialXShader {
        name: name.to_string(),
        info_id,
        base_color,
        metalness,
        roughness,
        opacity,
    })
}

fn read_preview(prim: &usd::Prim) -> Option<UsdPreviewMaterial> {
    let info_id = token_of(&attr_value(prim, "info:id")?)?;
    if info_id != "UsdPreviewSurface" {
        return None;
    }
    let parent = prim
        .path()
        .parent()
        .and_then(|p| p.name().map(str::to_string))
        .unwrap_or_else(|| prim.path().name().unwrap_or("Mat").to_string());
    Some(UsdPreviewMaterial {
        name: parent,
        diffuse_color: attr_value(prim, "inputs:diffuseColor")
            .as_ref()
            .and_then(vec3_of)
            .unwrap_or([0.18, 0.18, 0.18]),
        metallic: attr_value(prim, "inputs:metallic")
            .as_ref()
            .and_then(f32_of)
            .unwrap_or(0.0),
        roughness: attr_value(prim, "inputs:roughness")
            .as_ref()
            .and_then(f32_of)
            .unwrap_or(0.5),
        opacity: attr_value(prim, "inputs:opacity")
            .as_ref()
            .and_then(f32_of)
            .unwrap_or(1.0),
    })
}

fn is_known_shade(info_id: &str) -> bool {
    matches!(
        info_id,
        "UsdPreviewSurface"
            | "UsdUVTexture"
            | "UsdTransform2d"
            | "UsdPrimvarReader_float"
            | "UsdPrimvarReader_float2"
            | "UsdPrimvarReader_float3"
            | "UsdPrimvarReader_float4"
    )
}

fn is_standard_surface(info_id: &str) -> bool {
    info_id.contains("standard_surface")
}

fn matrices_of(v: &vt::Value) -> Vec<gf::Mat4d> {
    match v {
        vt::Value::Matrix4dVec(rows) => rows.clone(),
        vt::Value::Matrix4d(m) => vec![*m],
        _ => Vec::new(),
    }
}

fn trs_of(matrix: gf::Mat4d) -> LocalBind {
    let cols = matrix.0.map(|c| c as f32);
    if cols.iter().any(|c| !c.is_finite()) {
        return LocalBind::default();
    }
    let (scale, rotation, translation) = Mat4::from_cols_array(&cols).to_scale_rotation_translation();
    LocalBind {
        translation,
        rotation,
        scale,
    }
}

fn skeleton_asset(skel: &UsdSkeletonPrim) -> Skeleton {
    let names: Vec<String> = skel.joints.iter().map(|j| j.name.clone()).collect();
    let mut parents = Vec::new();
    let mut bind_pose = Vec::new();
    let mut worlds = Vec::new();
    // The first joint of each name among those before the current one.
    let mut earlier: HashMap<&str, u32> = HashMap::new();
    for (i, joint) in skel.joints.iter().enumerate() {
        let parent = parent_name(&joint.name).and_then(|p| earlier.get(p).copied());
        earlier.entry(joint.name.as_str()).or_insert(i as u32);
        let local = Mat4::from_translation(Vec3::from(joint.rest_translation));
        let world = match parent {
            Some(p) => worlds[p as usize] * local,
            None => local,
        };
        parents.push(parent);
        bind_pose.push(LocalBind {
            translation: Vec3::from(joint.rest_translation),
            rotation: Quat::IDENTITY,
            scale: Vec3::ONE,
        });
        worlds.push(world);
    }
    let inverse_bind_matrices = worlds.iter().map(|m| m.inverse()).collect();
    Skeleton {
        joint_names: names,
        parents,
        bind_pose,
        inverse_bind_matrices,
        sockets: Vec::new(),
    }
}

fn parent_name(joint: &str) -> Option<&str> {
    joint.rsplit_once('/').map(|(parent, _)| parent)
}

fn clip_asset(skel: &UsdSkeletonPrim) -> Option<AnimationClip> {
    if skel.samples.is_empty() {
        return None;
    }
    let duration = skel.samples.iter().map(|s| s.time).fold(0.0, f32::max);
    let mut clip = AnimationClip::empty(&skel.name, duration);
    for (joint, _) in skel.joints.iter().enumerate() {
        let times: Vec<f32> = skel.samples.iter().map(|s| s.time).collect();
        let values: Vec<Vec3> = skel
            .samples
            .iter()
            .map(|s| {
                Vec3::from(
                    s.translations
                        .get(joint)
                        .copied()
                        .unwrap_or(skel.joints[joint].rest_translation),
                )
            })
            .collect();
        clip.tracks.push(JointTrack {
            joint: joint as u32,
            translations: TrackCurve::Animated {
                times,
                values,
                exact_rotation: false,
            },
            rotations: TrackCurve::Static(Quat::IDENTITY),
            scales: TrackCurve::Static(Vec3::ONE),
        });
    }
    Some(clip)
}

fn node_animation_of(xforms: &[UsdXform]) -> Option<NodeAnimation> {
    let animated: Vec<&UsdXform> = xforms.iter().filter(|x| x.samples.len() >= 2).collect();
    if animated.is_empty() {
        return None;
    }
    let start = animated
        .iter()
        .flat_map(|x| x.samples.iter().map(|s| s.time))
        .fold(f32::INFINITY, f32::min);
    let end = animated
        .iter()
        .flat_map(|x| x.samples.iter().map(|s| s.time))
        .fold(0.0, f32::max);
    let mut nodes = Vec::new();
    for (index, xform) in animated.iter().enumerate() {
        let parent = xform
            .parent
            .as_ref()
            .and_then(|p| animated.iter().position(|o| &o.name == p && o.name != xform.name))
            .filter(|p| *p < index)
            .map(|p| p as u32);
        nodes.push(NodeTrack {
            node: MorphNode {
                index: index as u32,
                name: xform.name.clone(),
            },
            parent,
            is_joint: false,
            bind: LocalBind {
                translation: Vec3::from(xform.translation),
                rotation: Quat::IDENTITY,
                scale: Vec3::ONE,
            },
            matrix: None,
            translations: Some(NodeCurve {
                times: xform.samples.iter().map(|s| s.time).collect(),
                values: xform.samples.iter().map(|s| Vec3::from(s.translation)).collect(),
                interpolation: NodeInterpolation::Linear,
            }),
            rotations: None,
            scales: None,
        });
    }
    Some(NodeAnimation {
        version: NODE_TRACKS_VERSION,
        frame: Mat4::IDENTITY,
        start,
        end,
        nodes,
    })
}

fn map_materialx(shaders: &[UsdMaterialXShader]) -> (Vec<MaterialGraph>, Vec<String>) {
    let mut graphs = Vec::new();
    let mut unmapped = Vec::new();
    for shader in shaders {
        if !is_standard_surface(&shader.info_id) {
            continue;
        }
        let text = mtlx_document(shader);
        match import_materialx_str(&text, "assets/materials", &MaterialXSettings::default()) {
            Ok(imported) => {
                for warning in imported.report.unsupported() {
                    if !warning.node.is_empty() {
                        unmapped.push(warning.node.clone());
                    } else if !warning.category.is_empty() {
                        unmapped.push(warning.category.clone());
                    }
                }
                graphs.push(imported.graph);
            }
            Err(_) => unmapped.push(shader.info_id.clone()),
        }
    }
    (graphs, unmapped)
}

fn mtlx_document(shader: &UsdMaterialXShader) -> String {
    let mut inputs = String::new();
    if let Some(c) = shader.base_color {
        inputs.push_str(&format!(
            "<input name=\"base_color\" type=\"color3\" value=\"{:.8}, {:.8}, {:.8}\" />",
            c[0], c[1], c[2]
        ));
    }
    if let Some(v) = shader.metalness {
        inputs.push_str(&format!(
            "<input name=\"metalness\" type=\"float\" value=\"{v:.8}\" />"
        ));
    }
    if let Some(v) = shader.roughness {
        inputs.push_str(&format!(
            "<input name=\"specular_roughness\" type=\"float\" value=\"{v:.8}\" />"
        ));
    }
    if let Some(v) = shader.opacity {
        inputs.push_str(&format!(
            "<input name=\"opacity\" type=\"float\" value=\"{v:.8}\" />"
        ));
    }
    format!(
        r#"<?xml version="1.0"?>
<materialx version="1.38">
  <standard_surface name="SR" type="surfacemeshader">
    {inputs}
  </standard_surface>
  <surfacematerial name="M" type="material">
    <input name="surfaceshader" type="surfaceshader" nodename="SR" />
  </surfacematerial>
</materialx>"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"#usda 1.0
(
    metersPerUnit = 1
    upAxis = "Y"
    timeCodesPerSecond = 1
    startTimeCode = 0
    endTimeCode = 1
)

def Xform "World"
{
    float3 xformOp:translate.timeSamples = {
        0: (0, 0, 0),
        1: (2, 0, 0),
    }
    uniform token[] xformOpOrder = ["xformOp:translate"]

    def SkelRoot "Rig"
    {
        def Skeleton "Skel"
        {
            uniform token[] joints = ["root", "root/tip"]
            uniform matrix4d[] restTransforms = [
                ( (1, 0, 0, 0), (0, 1, 0, 0), (0, 0, 1, 0), (0, 0, 0, 1) ),
                ( (1, 0, 0, 0), (0, 1, 0, 0), (0, 0, 1, 0), (0, 1, 0, 1) )
            ]
            uniform matrix4d[] bindTransforms = [
                ( (1, 0, 0, 0), (0, 1, 0, 0), (0, 0, 1, 0), (0, 0, 0, 1) ),
                ( (1, 0, 0, 0), (0, 1, 0, 0), (0, 0, 1, 0), (0, 1, 0, 1) )
            ]
        }

        def SkelAnimation "Anim"
        {
            uniform token[] joints = ["root", "root/tip"]
            float3[] translations.timeSamples = {
                0: [(0, 0, 0), (0, 1, 0)],
                1: [(1, 0, 0), (0, 1, 0)]
            }
        }

        def Mesh "Body"
        {
            int[] faceVertexCounts = [3]
            int[] faceVertexIndices = [0, 1, 2]
            point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
            int[] primvars:skel:jointIndices = [0, 0, 1]
            float[] primvars:skel:jointWeights = [1, 1, 1]
            rel skel:skeleton = </World/Rig/Skel>
            rel skel:animationSource = </World/Rig/Anim>
            rel material:binding = </World/Looks/Paint>
        }
    }

    def Scope "Looks"
    {
        def Material "Paint"
        {
            token outputs:surface.connect = </World/Looks/Paint/Surf.outputs:surface>

            def Shader "Surf"
            {
                uniform token info:id = "UsdPreviewSurface"
                color3f inputs:diffuseColor = (0.2, 0.4, 0.8)
                float inputs:metallic = 0.25
                float inputs:roughness = 0.5
                float inputs:opacity = 1
            }

            def Shader "Mx"
            {
                uniform token info:id = "ND_standard_surface_surfaceshader"
                color3f inputs:base_color = (0.5, 0.25, 0.125)
                float inputs:metalness = 0
                float inputs:specular_roughness = 0.4
                float inputs:opacity = 1
            }

            def Shader "Noise"
            {
                uniform token info:id = "ND_noise3d_float"
            }
        }
    }
}
"#;

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() <= USD_EXCHANGE_TOLERANCE
    }

    fn close3(a: [f32; 3], b: [f32; 3]) -> bool {
        close(a[0], b[0]) && close(a[1], b[1]) && close(a[2], b[2])
    }

    fn sample_scene() -> UsdExchange {
        UsdExchange {
            meshes: vec![UsdMesh {
                name: "Body".into(),
                points: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
                face_vertex_counts: vec![3],
                face_vertex_indices: vec![0, 1, 2],
                material: Some("Paint".into()),
            }],
            materials: vec![UsdPreviewMaterial {
                name: "Paint".into(),
                diffuse_color: [0.2, 0.4, 0.8],
                metallic: 0.25,
                roughness: 0.5,
                opacity: 1.0,
            }],
            xforms: vec![UsdXform {
                name: "World".into(),
                parent: None,
                translation: [0.0, 0.0, 0.0],
                samples: vec![
                    UsdTranslateSample {
                        time: 0.0,
                        translation: [0.0, 0.0, 0.0],
                    },
                    UsdTranslateSample {
                        time: 1.0,
                        translation: [2.0, 0.0, 0.0],
                    },
                ],
            }],
            skeletons: vec![UsdSkeletonPrim {
                name: "Skel".into(),
                joints: vec![
                    UsdJoint {
                        name: "root".into(),
                        rest_translation: [0.0, 0.0, 0.0],
                    },
                    UsdJoint {
                        name: "root/tip".into(),
                        rest_translation: [0.0, 1.0, 0.0],
                    },
                ],
                samples: vec![
                    UsdSkelSample {
                        time: 0.0,
                        translations: vec![[0.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
                    },
                    UsdSkelSample {
                        time: 1.0,
                        translations: vec![[1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
                    },
                ],
            }],
            skins: vec![UsdSkin {
                mesh: "Body".into(),
                element_size: 1,
                joint_indices: vec![0, 0, 1],
                joint_weights: vec![1.0, 1.0, 1.0],
            }],
            materialx: vec![UsdMaterialXShader {
                name: "Mx".into(),
                info_id: "ND_standard_surface_surfaceshader".into(),
                base_color: Some([0.5, 0.25, 0.125]),
                metalness: Some(0.0),
                roughness: Some(0.4),
                opacity: Some(1.0),
            }],
        }
    }

    fn assert_scene_close(scene: &UsdExchange) {
        let mesh = scene.meshes.iter().find(|m| m.name == "Body").expect("mesh");
        assert_eq!(mesh.face_vertex_counts, vec![3]);
        assert_eq!(mesh.face_vertex_indices, vec![0, 1, 2]);
        assert!(close3(mesh.points[0], [0.0, 0.0, 0.0]));
        assert!(close3(mesh.points[1], [1.0, 0.0, 0.0]));
        assert!(close3(mesh.points[2], [0.0, 1.0, 0.0]));
        let paint = scene.materials.iter().find(|m| m.name == "Paint").expect("paint");
        assert!(close3(paint.diffuse_color, [0.2, 0.4, 0.8]));
        assert!(close(paint.metallic, 0.25));
        assert!(close(paint.roughness, 0.5));
        assert!(close(paint.opacity, 1.0));
        let skel = scene.skeletons.iter().find(|s| s.name == "Skel").expect("skel");
        assert_eq!(skel.joints[0].name, "root");
        assert_eq!(skel.joints[1].name, "root/tip");
        assert!(close3(skel.joints[1].rest_translation, [0.0, 1.0, 0.0]));
        assert!(close3(skel.samples[1].translations[0], [1.0, 0.0, 0.0]));
        let skin = scene.skins.iter().find(|s| s.mesh == "Body").expect("skin");
        assert_eq!(skin.joint_indices, vec![0, 0, 1]);
        assert!(skin.joint_weights.iter().all(|w| close(*w, 1.0)));
        let world = scene.xforms.iter().find(|x| x.name == "World").expect("xform");
        assert!(close3(world.samples[1].translation, [2.0, 0.0, 0.0]));
    }

    #[test]
    fn a_hand_written_usda_imports_mesh_skel_samples_and_reports_unmapped_mtlx() {
        let report = import_usd_exchange(
            UsdSource::Bytes {
                name: "fixture.usda",
                bytes: FIXTURE.as_bytes(),
            },
            &UsdImportSettings::default(),
        )
        .expect("import");
        assert_scene_close(&report.scene);
        let skeleton = report.skeleton.expect("skeleton asset");
        skeleton.validate().expect("skeleton");
        assert_eq!(
            skeleton.joint_names,
            vec!["root".to_string(), "root/tip".to_string()]
        );
        assert_eq!(skeleton.parents, vec![None, Some(0)]);
        assert!(close3(
            skeleton.bind_pose[1].translation.to_array(),
            [0.0, 1.0, 0.0]
        ));
        let clip = report.clip.expect("clip");
        assert!(close(clip.duration, 1.0));
        assert_eq!(clip.tracks.len(), 2);
        assert!(close3(
            clip.tracks[0].translations.sample(1.0).to_array(),
            [1.0, 0.0, 0.0]
        ));
        let nodes = report.node_animation.expect("node animation");
        assert!(close(nodes.end, 1.0));
        let translated = nodes.nodes[0]
            .translations
            .as_ref()
            .expect("channel")
            .sample(1.0)
            .expect("sample");
        assert!(close3(translated.to_array(), [2.0, 0.0, 0.0]));
        assert_eq!(report.material_graphs.len(), 1);
        assert!(report.unmapped_mtlx.iter().any(|n| n == "ND_noise3d_float"));
    }

    #[test]
    fn usdc_round_trip_matches_mesh_skel_and_animation_within_tolerance() {
        let scene = sample_scene();
        let bytes = export_usdc(&scene).expect("export");
        assert!(bytes.starts_with(b"PXR-USDC"), "crate magic");
        let report = import_usd_exchange(
            UsdSource::Bytes {
                name: "round.usdc",
                bytes: &bytes,
            },
            &UsdImportSettings::default(),
        )
        .expect("import");
        assert_scene_close(&report.scene);
        let skeleton = report.skeleton.expect("skeleton");
        skeleton.validate().expect("valid");
        let clip = report.clip.expect("clip");
        assert!(close3(
            clip.tracks[0].translations.sample(1.0).to_array(),
            [1.0, 0.0, 0.0]
        ));
        assert!(close3(
            clip.tracks[1].translations.sample(0.0).to_array(),
            [0.0, 1.0, 0.0]
        ));
        let nodes = report.node_animation.expect("nodes");
        let at_one = nodes.nodes[0]
            .translations
            .as_ref()
            .expect("keys")
            .sample(1.0)
            .expect("sample");
        assert!(close3(at_one.to_array(), [2.0, 0.0, 0.0]));
        assert!(!report.material_graphs.is_empty());
    }

    #[test]
    fn exchange_obeys_import_limits_across_meshes_and_nested_prims() {
        let mut scene = sample_scene();
        let mut other = scene.meshes[0].clone();
        other.name = "Second".into();
        scene.meshes.push(other);
        let bytes = export_usdc(&scene).expect("crate");
        let source = UsdSource::Bytes {
            name: "two.usdc",
            bytes: &bytes,
        };
        let mut settings = UsdImportSettings::default();
        settings.limits.max_vertices = 6;
        settings.limits.max_indices = 6;
        settings.limits.max_polygon_corners = 3;
        let report = import_usd_exchange(source, &settings).expect("exact limits");
        assert_eq!(report.scene.meshes.len(), 2);
        for limit in ["vertices", "indices", "corners", "depth"] {
            let mut smaller = settings.clone();
            match limit {
                "vertices" => smaller.limits.max_vertices -= 1,
                "indices" => smaller.limits.max_indices -= 1,
                "corners" => smaller.limits.max_polygon_corners -= 1,
                _ => smaller.limits.max_hierarchy_depth = 1,
            }
            assert!(
                matches!(import_usd_exchange(source, &smaller), Err(UsdError::Limit(_))),
                "{limit}"
            );
        }
    }

    #[test]
    fn export_rejects_nonfinite_rig_and_shader_data() {
        let mut scene = sample_scene();
        scene.skeletons[0].joints[0].rest_translation[0] = f32::NAN;
        assert!(matches!(export_usdc(&scene), Err(UsdError::Settings(_))));
        let mut scene = sample_scene();
        scene.skeletons[0].samples[0].time = f32::INFINITY;
        assert!(matches!(export_usdc(&scene), Err(UsdError::Settings(_))));
        let mut scene = sample_scene();
        scene.skeletons[0].samples[0].translations[0][2] = f32::NAN;
        assert!(matches!(export_usdc(&scene), Err(UsdError::Settings(_))));
        let mut scene = sample_scene();
        scene.skins[0].joint_weights[0] = f32::NEG_INFINITY;
        assert!(matches!(export_usdc(&scene), Err(UsdError::Settings(_))));
        let mut scene = sample_scene();
        scene.materialx[0].roughness = Some(f32::NAN);
        assert!(matches!(export_usdc(&scene), Err(UsdError::Settings(_))));
    }

    #[test]
    fn a_crate_file_round_trips_from_disk() {
        let dir = regia_test_utils::unique_temp_dir("usd-exchange");
        let path = dir.join("scene.usdc");
        let bytes = export_usdc(&sample_scene()).expect("export");
        let tmp = dir.join("scene.usdc.partial");
        std::fs::write(&tmp, &bytes).expect("tmp");
        std::fs::rename(&tmp, &path).expect("rename");
        let report =
            import_usd_exchange(UsdSource::File(&path), &UsdImportSettings::default()).expect("file");
        assert_scene_close(&report.scene);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The clip holds one key per joint and time sample, whatever the samples hold: a small file
    /// with many joints and many empty samples asked for their product.
    #[test]
    fn joints_times_samples_are_limited() {
        let stage = |joints: usize, samples: usize| {
            let names: Vec<String> = (0..joints).map(|j| format!("\"j{j}\"")).collect();
            let rows: Vec<String> = (0..samples).map(|t| format!("{t}: []")).collect();
            let text = format!(
                "#usda 1.0\n(\n    metersPerUnit = 1\n    upAxis = \"Y\"\n)\ndef SkelRoot \"Rig\"\n{{\n\
                 def Skeleton \"Skel\"\n{{\nuniform token[] joints = [{}]\nuniform matrix4d[] restTransforms = [\
                 ( (1, 0, 0, 0), (0, 1, 0, 0), (0, 0, 1, 0), (0, 0, 0, 1) )]\n}}\n\
                 def SkelAnimation \"Anim\"\n{{\nfloat3[] translations.timeSamples = {{{}}}\n}}\n}}\n",
                names.join(", "),
                rows.join(", ")
            );
            let source = UsdSource::Bytes {
                name: "rig.usda",
                bytes: text.as_bytes(),
            };
            import_usd_exchange(source, &UsdImportSettings::default())
        };
        let report = stage(64, 100).expect("a small rig imports");
        assert_eq!(report.clip.expect("clip").tracks.len(), 64);
        let err = stage(8192, 4200).map(|_| ()).expect_err("34 million keys");
        assert!(matches!(err, UsdError::Limit(_)), "{err}");
        assert!(err.to_string().contains("animation keys"), "{err}");
    }
}
