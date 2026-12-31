// SPDX-License-Identifier: MPL-2.0
//! `KHR_gaussian_splatting` point primitives of glTF 2.0.
//!
//! The extension keeps every value as an accessor attribute of a `POINTS` primitive, in the units of
//! [`GaussianSplat`]: linear standard deviations and opacity, XYZW unit quaternions, and spherical
//! harmonics in the basis the renderer uses. Decoding is a copy, then the node's world transform.
//!
//! The `gltf` crate does not know the extension, whose attribute names its validation refuses. The
//! splat primitives are read from the raw JSON, and the crate gets a copy of the file in which they
//! are plain point primitives, so buffers, compression extensions and index checks stay shared with
//! the mesh importer.
use super::transform::{
    IDENTITY, MIN_SCALE, Mat3, SplatTransform, mul, mul_vec, normalize_quat, quat_to_mat,
};
use super::{
    MAX_FILE_BYTES, SplatImport, SplatSourceError, SplatSourceFormat, SplatSourceInfo, clip, too_large, warn,
};
use crate::gltf_normalize::{Normalized, accessor_layout, normalize, raw_json, read_floats};
use crate::{Forward, ImportError};
use gltf::json::Root;
use gltf::json::accessor::{ComponentType, Type};
use regia_asset::gaussian_splats::{GaussianSplat, MAX_SPLATS, SplatAsset};
use serde_json::{Value, json};
use std::path::Path;

const EXTENSION: &str = "KHR_gaussian_splatting";

/// The ellipsoid kernel, the one the ratified extension defines.
const KERNEL: &str = "ellipse";
const COLOR_SPACES: [&str; 2] = ["srgb_rec709_display", "lin_rec709_display"];
const PROJECTION: &str = "perspective";
const SORTING: &str = "cameraDistance";

/// glTF primitive mode `POINTS`.
const POINTS: u64 = 0;

fn invalid(message: impl std::fmt::Display) -> SplatSourceError {
    SplatSourceError::new("splat_gltf_invalid", format!("{EXTENSION}: {message}"))
}

fn unsupported(message: impl std::fmt::Display) -> SplatSourceError {
    SplatSourceError::new("splat_gltf_unsupported", format!("{EXTENSION}: {message}"))
}

fn array<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn lists(value: &Value, key: &str) -> bool {
    array(value, key).iter().any(|name| name == EXTENSION)
}

fn extension_of(primitive: &Value) -> Option<&Value> {
    primitive.get("extensions")?.get(EXTENSION)
}

/// Whether a `.gltf` or `.glb` is a splat capture: a primitive carries the extension, or the file
/// requires it. A file that only lists it as used is an ordinary glTF.
#[must_use]
pub fn is_gaussian_gltf(bytes: &[u8]) -> bool {
    // Most glTF files never name the extension: they skip the extra JSON parse.
    crate::gltf_extensions::json_chunk(bytes)
        .is_some_and(|json| json.windows(EXTENSION.len()).any(|w| w == EXTENSION.as_bytes()))
        && is_splat_root(&raw_json(bytes))
}

/// Rewrites a `KHR_gaussian_splatting` glTF/GLB JSON to plain point primitives so standard glTF
/// parsers can inspect container metadata (such as external buffer URIs for sidecar tracking).
pub(crate) fn strip_splat_primitives(bytes: &[u8]) -> Option<Vec<u8>> {
    is_gaussian_gltf(bytes).then(|| plain_points(raw_json(bytes)))
}

fn is_splat_root(raw: &Value) -> bool {
    lists(raw, "extensionsRequired")
        || array(raw, "meshes")
            .iter()
            .flat_map(|mesh| array(mesh, "primitives"))
            .any(|primitive| extension_of(primitive).is_some())
}

/// The accessors of one splat primitive.
#[derive(Clone, Debug)]
struct Primitive {
    /// `mesh M primitive P`, for messages.
    place: String,
    position: usize,
    rotation: usize,
    scale: usize,
    opacity: usize,
    /// `(degree + 1)²` accessors in band order.
    sh: Vec<usize>,
    degree: u32,
    color_space: &'static str,
}

/// Imports every splat primitive the default scene places, as one capture in glTF world axes.
///
/// `base` is the folder relative buffer URIs are read from; without one the buffers must be embedded.
/// `settings` is the glTF `.meta` settings string, of which `scale` and an explicit `forward: Convert`
/// apply. Unlike a mesh, a capture keeps the file's axes when `forward` is absent.
///
/// # Errors
/// `splat_gltf_invalid` for a primitive that breaks the extension's rules, `splat_gltf_unsupported`
/// for a kernel, color space or nested extension the importer cannot read and for a file that mixes
/// splats with other geometry, `splat_limit` past a limit, or the glTF importer's own error.
#[tracing::instrument(skip_all)]
pub fn import_gaussian_gltf(
    bytes: &[u8],
    base: Option<&Path>,
    settings: Option<&str>,
) -> Result<SplatImport, ImportError> {
    if bytes.len() > MAX_FILE_BYTES {
        return Err(too_large().into());
    }
    crate::gltf_import::reject_hostile_glb_header(bytes).map_err(ImportError::Gltf)?;
    let raw = raw_json(bytes);
    let mut info = SplatSourceInfo::new(SplatSourceFormat::Gltf);
    let meshes = read_primitives(&raw, &mut info.warnings)?;
    let Some(first) = meshes.iter().flatten().next() else {
        return Err(invalid("the file has no splat primitive").into());
    };
    let color_space = first.color_space;
    if let Some(other) = meshes.iter().flatten().find(|p| p.color_space != color_space) {
        return Err(unsupported(format!(
            "{} is {} and {} is {color_space}; one capture holds one color space",
            other.place, other.color_space, first.place
        ))
        .into());
    }
    info.color_space = Some(color_space.into());

    let (mut gltf, raw) = crate::gltf_import::checked_parse(&plain_points(raw))?;
    if bytes.starts_with(b"glTF") {
        gltf.blob = gltf::Glb::from_slice(bytes)
            .map_err(|e| ImportError::Gltf(e.to_string()))?
            .bin
            .map(std::borrow::Cow::into_owned);
    }
    let buffers = crate::gltf_import::load_buffers(&gltf, &raw, base)?;
    let Normalized {
        document,
        buffers,
        data,
    } = normalize(gltf.document, &raw, buffers)?;

    let degree = meshes.iter().flatten().map(|p| p.degree).max().unwrap_or(0);
    let placements = place_meshes(
        &document,
        &meshes,
        root_matrix(settings),
        &data.instances,
        &mut info.warnings,
    )?;
    let mut splats = Vec::new();
    for (mesh, transform) in &placements {
        for primitive in &meshes[*mesh] {
            append(primitive, document.as_json(), &buffers, transform, &mut splats)?;
        }
    }
    let asset = SplatAsset::new(degree, splats).map_err(invalid)?;
    Ok(SplatImport { asset, info })
}

/// The splat primitives of every mesh, checked as far as the JSON alone allows.
fn read_primitives(raw: &Value, warnings: &mut Vec<String>) -> Result<Vec<Vec<Primitive>>, SplatSourceError> {
    let mut ordinary = None;
    let mut splats = false;
    let mut meshes = Vec::new();
    for (m, mesh) in array(raw, "meshes").iter().enumerate() {
        let mut primitives = Vec::new();
        for (p, primitive) in array(mesh, "primitives").iter().enumerate() {
            let place = format!("mesh {m} primitive {p}");
            if let Some(extension) = extension_of(primitive) {
                splats = true;
                primitives.push(read_primitive(primitive, extension, place, warnings)?);
            } else if ordinary.is_none() {
                ordinary = Some(place);
            }
        }
        meshes.push(primitives);
    }
    if let Some(place) = ordinary.filter(|_| splats) {
        return Err(unsupported(format!(
            "{place} is ordinary geometry; keep splats and meshes in separate files"
        )));
    }
    if !array(raw, "animations").is_empty() {
        warn(
            warnings,
            "animations are ignored: a splat capture is static".into(),
        );
    }
    Ok(meshes)
}

fn read_primitive(
    primitive: &Value,
    extension: &Value,
    place: String,
    warnings: &mut Vec<String>,
) -> Result<Primitive, SplatSourceError> {
    let wrong = |what: String| invalid(format!("{place}: {what}"));
    if !extension.is_object() {
        return Err(wrong("the extension is not an object".into()));
    }
    // An absent mode is TRIANGLES.
    let mode = primitive.get("mode").map_or(Some(4), Value::as_u64);
    if mode != Some(POINTS) {
        return Err(wrong("the primitive mode is not POINTS".into()));
    }
    let text = |key: &str, default: Option<&'static str>| match extension.get(key) {
        Some(Value::String(value)) => Ok(value.as_str()),
        Some(_) => Err(wrong(format!("`{key}` is not a string"))),
        None => default.ok_or_else(|| wrong(format!("`{key}` is missing"))),
    };
    let kernel = text("kernel", None)?;
    let color_space = text("colorSpace", None)?;
    if kernel != KERNEL {
        return Err(unsupported(format!(
            "{place}: kernel `{}` is unknown",
            clip(kernel)
        )));
    }
    let color_space = COLOR_SPACES
        .into_iter()
        .find(|known| *known == color_space)
        .ok_or_else(|| unsupported(format!("{place}: color space `{}` is unknown", clip(color_space))))?;
    // Both only steer a renderer, and the engine has one projection and one order.
    for (key, known) in [("projection", PROJECTION), ("sortingMethod", SORTING)] {
        let value = text(key, Some(known))?;
        if value != known {
            warn(warnings, format!("{key} `{}` is drawn as `{known}`", clip(value)));
        }
    }
    let nested: Vec<&String> = extension
        .get("extensions")
        .and_then(Value::as_object)
        .map(|names| names.keys().collect())
        .unwrap_or_default();

    let Some(attributes) = primitive.get("attributes").and_then(Value::as_object) else {
        return Err(wrong("the primitive has no attributes".into()));
    };
    let accessor = |name: &str| match attributes.get(name) {
        None => Ok(None),
        Some(value) => value
            .as_u64()
            .and_then(|index| usize::try_from(index).ok())
            .map(Some)
            .ok_or_else(|| wrong(format!("attribute {name} is not an accessor index"))),
    };
    let required = |name: &str| {
        accessor(name)?.ok_or_else(|| match nested.first() {
            Some(extension) => unsupported(format!(
                "{place}: `{}` holds the splats and the importer cannot read it",
                clip(extension)
            )),
            None => wrong(format!("attribute {name} is missing")),
        })
    };
    let position = required("POSITION")?;
    let rotation = required(&format!("{EXTENSION}:ROTATION"))?;
    let scale = required(&format!("{EXTENSION}:SCALE"))?;
    let opacity = required(&format!("{EXTENSION}:OPACITY"))?;
    let mut sh = vec![required(&coefficient_name(0, 0))?];
    let mut degree = 0;
    for l in 1..=3 {
        let mut band = Vec::new();
        for m in 0..=2 * l {
            band.extend(accessor(&coefficient_name(l, m))?);
        }
        if band.is_empty() {
            continue;
        }
        if band.len() as u32 != 2 * l + 1 || degree + 1 != l {
            return Err(wrong(format!(
                "spherical harmonics of degree {l} are incomplete or lack a lower degree"
            )));
        }
        degree = l;
        sh.extend(band);
    }
    for name in attributes.keys() {
        let Some(semantic) = name
            .strip_prefix(EXTENSION)
            .and_then(|rest| rest.strip_prefix(':'))
        else {
            continue;
        };
        let known = matches!(semantic, "ROTATION" | "SCALE" | "OPACITY")
            || (0..=3).any(|l| (0..=2 * l).any(|m| coefficient_name(l, m) == *name));
        if !known && semantic.starts_with("SH_") {
            return Err(wrong(format!(
                "attribute {} is not one of degree 0 to 3",
                clip(name)
            )));
        }
        if !known {
            warn(warnings, format!("attribute {} is ignored", clip(name)));
        }
    }
    for name in nested {
        warn(warnings, format!("nested extension `{}` is ignored", clip(name)));
    }
    if !array(primitive, "targets").is_empty() {
        warn(
            warnings,
            "morph targets are ignored: a splat capture is static".into(),
        );
    }
    Ok(Primitive {
        place,
        position,
        rotation,
        scale,
        opacity,
        sh,
        degree,
        color_space,
    })
}

fn coefficient_name(degree: u32, index: u32) -> String {
    format!("{EXTENSION}:SH_DEGREE_{degree}_COEF_{index}")
}

/// The file's JSON with every splat primitive reduced to its positions and the extension's name gone.
fn plain_points(mut raw: Value) -> Vec<u8> {
    for key in ["extensionsRequired", "extensionsUsed"] {
        if let Some(names) = raw.get_mut(key).and_then(Value::as_array_mut) {
            names.retain(|name| name != EXTENSION);
        }
    }
    let meshes = raw.get_mut("meshes").and_then(Value::as_array_mut);
    for mesh in meshes.into_iter().flatten() {
        let mut found = false;
        let primitives = mesh.get_mut("primitives").and_then(Value::as_array_mut);
        for primitive in primitives.into_iter().flatten() {
            if extension_of(primitive).is_some() {
                found = true;
                *primitive =
                    json!({"mode": POINTS, "attributes": {"POSITION": primitive["attributes"]["POSITION"]}});
            }
        }
        // Morph weights without targets do not validate.
        if let Some(mesh) = mesh.as_object_mut().filter(|_| found) {
            mesh.remove("weights");
        }
    }
    raw.to_string().into_bytes()
}

/// The `.meta` scale and an explicit half turn.
fn root_matrix(settings: Option<&str>) -> Mat3 {
    let parsed = crate::gltf_settings::GltfImporterSettings::from_meta_string(settings);
    let scale = f64::from(parsed.import_scale());
    let turned = match crate::gltf_settings::explicit_forward(settings) {
        Some(Forward::Convert) => -scale,
        Some(Forward::Keep) | None => scale,
    };
    [[turned, 0.0, 0.0], [0.0, scale, 0.0], [0.0, 0.0, turned]]
}

/// An affine map: columns and translation.
#[derive(Clone, Copy)]
struct Affine {
    linear: Mat3,
    translation: [f64; 3],
}

impl Affine {
    fn then_local(&self, local: &Self) -> Self {
        let moved = mul_vec(&self.linear, local.translation);
        Self {
            linear: mul(&self.linear, &local.linear),
            translation: std::array::from_fn(|i| moved[i] + self.translation[i]),
        }
    }
}

fn local_affine(node: &gltf::Node) -> Result<Affine, SplatSourceError> {
    match node.transform() {
        gltf::scene::Transform::Matrix { matrix } => {
            let column = |c: usize| std::array::from_fn(|r| f64::from(matrix[c][r]));
            Ok(Affine {
                linear: [column(0), column(1), column(2)],
                translation: column(3),
            })
        }
        gltf::scene::Transform::Decomposed {
            translation,
            rotation,
            scale,
        } => {
            // Identity stays exact, so an unmoved capture keeps its bits.
            let axes = if rotation == [0.0, 0.0, 0.0, 1.0] {
                IDENTITY
            } else {
                normalize_quat(rotation.map(f64::from))
                    .map(quat_to_mat)
                    .ok_or_else(|| invalid(format!("node {} has a zero rotation", node.index())))?
            };
            Ok(Affine {
                linear: std::array::from_fn(|c| axes[c].map(|v| v * f64::from(scale[c]))),
                translation: translation.map(f64::from),
            })
        }
    }
}

/// Every `(mesh, world transform)` the scene draws splats at, in node order.
fn place_meshes(
    document: &gltf::Document,
    meshes: &[Vec<Primitive>],
    root: Mat3,
    instances: &std::collections::BTreeMap<usize, Vec<[f32; 16]>>,
    warnings: &mut Vec<String>,
) -> Result<Vec<(usize, SplatTransform)>, SplatSourceError> {
    let root = Affine {
        linear: root,
        translation: [0.0; 3],
    };
    let holds_splats = |mesh: usize| meshes.get(mesh).is_some_and(|primitives| !primitives.is_empty());
    if document.nodes().len() == 0 {
        let transform = SplatTransform::from_node(root.linear, root.translation).map_err(unsupported)?;
        return Ok((0..meshes.len())
            .filter(|mesh| holds_splats(*mesh))
            .map(|mesh| (mesh, transform.clone()))
            .collect());
    }
    let mut roots: Vec<gltf::Node> = match document.default_scene().or_else(|| document.scenes().next()) {
        Some(scene) => scene.nodes().collect(),
        None => {
            let mut child = vec![false; document.nodes().len()];
            for node in document.nodes().flat_map(|node| node.children()) {
                child[node.index()] = true;
            }
            document.nodes().filter(|node| !child[node.index()]).collect()
        }
    };
    roots.reverse();
    let mut stack: Vec<(gltf::Node, Affine)> = roots.into_iter().map(|node| (node, root)).collect();
    let mut visited = vec![false; document.nodes().len()];
    let mut placements = Vec::new();
    while let Some((node, parent)) = stack.pop() {
        if std::mem::replace(&mut visited[node.index()], true) {
            continue;
        }
        let world = parent.then_local(&local_affine(&node)?);
        if let Some(mesh) = node
            .mesh()
            .map(|mesh| mesh.index())
            .filter(|mesh| holds_splats(*mesh))
        {
            let place = format!("node {}", node.index());
            if instances.contains_key(&node.index()) {
                return Err(unsupported(format!(
                    "{place}: EXT_mesh_gpu_instancing on splats is not read"
                )));
            }
            if node.skin().is_some() {
                warn(warnings, "skins are ignored: a splat capture is static".into());
            }
            let transform = SplatTransform::from_node(world.linear, world.translation)
                .map_err(|why| unsupported(format!("{place}: {why}")))?;
            placements.push((mesh, transform));
        }
        let first = stack.len();
        stack.extend(node.children().map(|child| (child, world)));
        stack[first..].reverse();
    }
    if placements.is_empty() {
        return Err(invalid("no node of the scene places a splat primitive"));
    }
    Ok(placements)
}

/// Whether an attribute may be stored this way.
type Accepts = fn(ComponentType, bool, Type) -> bool;

fn float3(component: ComponentType, _: bool, kind: Type) -> bool {
    component == ComponentType::F32 && kind == Type::Vec3
}

fn rotation_layout(component: ComponentType, normalized: bool, kind: Type) -> bool {
    kind == Type::Vec4
        && match component {
            ComponentType::F32 => true,
            ComponentType::I8 | ComponentType::I16 => normalized,
            _ => false,
        }
}

fn scale_layout(component: ComponentType, _: bool, kind: Type) -> bool {
    kind == Type::Vec3
        && matches!(
            component,
            ComponentType::F32 | ComponentType::U8 | ComponentType::U16
        )
}

fn opacity_layout(component: ComponentType, normalized: bool, kind: Type) -> bool {
    kind == Type::Scalar
        && match component {
            ComponentType::F32 => true,
            ComponentType::U8 | ComponentType::U16 => normalized,
            _ => false,
        }
}

/// Decodes one placed primitive onto the end of `out`.
fn append(
    primitive: &Primitive,
    json: &Root,
    buffers: &[Vec<u8>],
    transform: &SplatTransform,
    out: &mut Vec<GaussianSplat>,
) -> Result<(), SplatSourceError> {
    let place = &primitive.place;
    let count_of = |index: usize| {
        let accessor = json
            .accessors
            .get(index)
            .ok_or_else(|| invalid(format!("{place}: accessor {index} does not exist")))?;
        let count = accessor.count.0;
        // More edits than elements would let a small file repeat work without bound.
        if accessor
            .sparse
            .as_ref()
            .is_some_and(|sparse| sparse.count.0 > count)
        {
            return Err(invalid(format!(
                "{place}: accessor {index} has more sparse edits than elements"
            )));
        }
        Ok(count)
    };
    let count = count_of(primitive.position)?;
    let total = usize::try_from(count)
        .ok()
        .and_then(|count| count.checked_add(out.len()));
    let Some(total) = total.filter(|total| *total <= MAX_SPLATS) else {
        return Err(SplatSourceError::new(
            "splat_limit",
            format!("{EXTENSION}: more than {MAX_SPLATS} splats"),
        ));
    };
    if count == 0 {
        return Err(invalid(format!("{place} has no splats")));
    }
    let read = |index: usize, name: &str, accepts: Accepts| {
        let found = count_of(index)?;
        if found != count {
            return Err(invalid(format!(
                "{place}: {name} has {found} elements, POSITION has {count}"
            )));
        }
        let accessor = &json.accessors[index];
        if !accessor_layout(accessor)
            .is_some_and(|(component, kind)| accepts(component, accessor.normalized, kind))
        {
            return Err(invalid(format!(
                "{place}: {name} has an accessor type the extension does not allow"
            )));
        }
        read_floats(json, buffers, index).map_err(|e| invalid(format!("{place}: {name}: {e}")))
    };

    let start = out.len();
    let positions = read(primitive.position, "POSITION", float3)?;
    out.resize(total, GaussianSplat::default());
    let new = &mut out[start..];
    for (splat, position) in new.iter_mut().zip(positions.as_chunks::<3>().0) {
        splat.position = *position;
    }
    drop(positions);
    let rotations = read(primitive.rotation, "ROTATION", rotation_layout)?;
    for (i, (splat, rotation)) in new.iter_mut().zip(rotations.as_chunks::<4>().0).enumerate() {
        splat.rotation = normalize_quat(rotation.map(f64::from))
            .ok_or_else(|| invalid(format!("{place}: ROTATION of splat {i} is not a rotation")))?
            .map(|v| v as f32);
    }
    drop(rotations);
    let scales = read(primitive.scale, "SCALE", scale_layout)?;
    for (i, (splat, scale)) in new.iter_mut().zip(scales.as_chunks::<3>().0).enumerate() {
        if !scale.iter().all(|v| v.is_finite() && *v >= 0.0) {
            return Err(invalid(format!(
                "{place}: SCALE of splat {i} is negative or not finite"
            )));
        }
        // A flat splat is legal here; the asset needs a positive extent.
        splat.scale = scale.map(|v| v.max(MIN_SCALE));
    }
    drop(scales);
    let opacities = read(primitive.opacity, "OPACITY", opacity_layout)?;
    for (i, (splat, opacity)) in new.iter_mut().zip(opacities).enumerate() {
        if !(0.0..=1.0).contains(&opacity) {
            return Err(invalid(format!(
                "{place}: OPACITY of splat {i} is outside 0 to 1"
            )));
        }
        splat.opacity = opacity;
    }
    for (coefficient, accessor) in primitive.sh.iter().enumerate() {
        let values = read(*accessor, "a spherical-harmonic coefficient", float3)?;
        for (splat, value) in new.iter_mut().zip(values.as_chunks::<3>().0) {
            splat.sh[coefficient] = *value;
        }
    }
    if !transform.is_identity() {
        for splat in new {
            transform.apply(splat, primitive.degree);
        }
    }
    Ok(())
}
