// SPDX-License-Identifier: MPL-2.0
//! `editor.model_preview`: a glTF/GLB drawn on the viewer stage with a placement and a tint per
//! node part (`book/agents/model-preview.md`). It reads the per-node view
//! ([`crate::mesh_source::load_gltf_model_nodes`]), maps each drawn part to a stable object
//! identity and draws through [`crate::asset_viewer::render_placed_part_overrides`], so an
//! explode, hinge or selection changes matrices and per-instance overrides only: the shared mesh
//! and material resources stay resident between calls.

use std::sync::Arc;

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::math::{EulerRot, Mat4, Quat, Vec3};
use regia_ecs::prelude::*;
use regia_render::{CpuMaterial, DebugView, DebugViewMode, RenderOverride};
use serde_json::{Value, json};

use crate::asset_viewer::{PlacedPart, is_stage_debug_view_supported, placed_part_object_key};
use crate::mesh_source::{
    GltfLoadOptions, LoadedMapReport, LoadedModelNodes, ModelNodeKind, load_gltf_model_nodes,
};
use crate::viewport_agent::Handler;

/// `data.reason` when the file cannot be loaded (unreadable, refused, or no triangles left).
pub const REASON_MODEL_LOAD_FAILED: &str = "model_load_failed";
/// `data.reason` when a placement names a node that is not in the default scene.
pub const REASON_NODE_NOT_IN_SCENE: &str = "node_not_in_scene";
/// `data.reason` when a placement names a node with no drawn geometry (an empty, a socket, a
/// collision hull, or a mesh the LOD filter left out).
pub const REASON_NODE_HAS_NO_GEOMETRY: &str = "node_has_no_geometry";
/// `data.reason` when a placement names a part ordinal the node does not have.
pub const REASON_PART_NOT_IN_NODE: &str = "part_not_in_node";
/// `data.reason` when a placement has a malformed, non-finite or unknown field.
pub const REASON_PLACEMENT_INVALID: &str = "placement_invalid";
/// `data.reason` when the off-screen render fails.
pub const REASON_PREVIEW_RENDER_FAILED: &str = "preview_render_failed";
/// `data.reason` when `debug_view` names an unknown or unsupported stage debug view mode.
pub const REASON_DEBUG_VIEW_UNSUPPORTED: &str = "debug_view_unsupported";

/// The most placements one call accepts.
const MAX_PLACEMENTS: usize = 4096;

pub(crate) fn with_reason(mut error: RpcError, reason: &str) -> RpcError {
    if let Some(data) = error.data.as_mut().and_then(Value::as_object_mut) {
        data.insert("reason".into(), Value::String(reason.into()));
    }
    error
}

fn invalid(message: impl Into<String>) -> RpcError {
    with_reason(RpcError::invalid_params(message), REASON_PLACEMENT_INVALID)
}

/// Which frame a placement's translate/rotate/scale is expressed in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Space {
    /// The model's frame: the move and turn pivot on the model origin.
    Model,
    /// The node's own frame: a turn pivots on the node's origin (a hinge at its authored joint).
    Node,
}

/// One entry of the `placements` parameter.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Placement {
    node: usize,
    part: Option<usize>,
    space: Space,
    matrix: Mat4,
    over: RenderOverride,
}

fn finite(value: f64) -> Option<f32> {
    let narrowed = value as f32;
    narrowed.is_finite().then_some(narrowed)
}

fn number_list<const N: usize>(entry: &Value, key: &str) -> Result<Option<[f32; N]>, RpcError> {
    let Some(value) = entry.get(key).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let list = value
        .as_array()
        .filter(|items| items.len() == N)
        .ok_or_else(|| invalid(format!("`{key}` must be a list of {N} numbers")))?;
    let mut out = [0.0f32; N];
    for (slot, item) in out.iter_mut().zip(list) {
        *slot = item
            .as_f64()
            .and_then(finite)
            .ok_or_else(|| invalid(format!("`{key}` must hold finite numbers")))?;
    }
    Ok(Some(out))
}

fn unit_number(entry: &Value, key: &str) -> Result<Option<f32>, RpcError> {
    let Some(value) = entry.get(key).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let number = value
        .as_f64()
        .and_then(finite)
        .filter(|n| (0.0..=1.0).contains(n))
        .ok_or_else(|| invalid(format!("`{key}` must be a number from 0 to 1")))?;
    Ok(Some(number))
}

fn index(entry: &Value, key: &str) -> Result<Option<usize>, RpcError> {
    let Some(value) = entry.get(key).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    value
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .map(Some)
        .ok_or_else(|| invalid(format!("`{key}` must be a whole number")))
}

const PLACEMENT_KEYS: [&str; 9] = [
    "node",
    "part",
    "space",
    "translate",
    "rotate",
    "scale",
    "tint",
    "alpha",
    "xray",
];

fn parse_placement(entry: &Value) -> Result<Placement, RpcError> {
    let object = entry
        .as_object()
        .ok_or_else(|| invalid("each placement must be an object"))?;
    if let Some(key) = object.keys().find(|key| !PLACEMENT_KEYS.contains(&key.as_str())) {
        return Err(invalid(format!(
            "unknown placement field `{key}` (node, part, space, translate, rotate, scale, tint, alpha, xray)"
        )));
    }
    let node =
        index(entry, "node")?.ok_or_else(|| invalid("each placement needs a `node` (glTF node index)"))?;
    let space = match entry.get("space").and_then(Value::as_str) {
        None | Some("model") => Space::Model,
        Some("node") => Space::Node,
        Some(other) => return Err(invalid(format!("unknown `space` `{other}` (model, node)"))),
    };
    if entry.get("space").is_some_and(|v| !v.is_string() && !v.is_null()) {
        return Err(invalid("`space` must be a string (model, node)"));
    }
    let translate = number_list::<3>(entry, "translate")?.map_or(Vec3::ZERO, Vec3::from_array);
    let degrees = number_list::<3>(entry, "rotate")?.unwrap_or([0.0; 3]);
    let scale = match entry.get("scale").filter(|v| !v.is_null()) {
        None => Vec3::ONE,
        Some(Value::Number(n)) => {
            let uniform = n
                .as_f64()
                .and_then(finite)
                .ok_or_else(|| invalid("`scale` must be finite"))?;
            Vec3::splat(uniform)
        }
        Some(_) => number_list::<3>(entry, "scale")?.map_or(Vec3::ONE, Vec3::from_array),
    };
    let rotation = Quat::from_euler(
        EulerRot::XYZ,
        degrees[0].to_radians(),
        degrees[1].to_radians(),
        degrees[2].to_radians(),
    );
    let matrix = Mat4::from_scale_rotation_translation(scale, rotation, translate);
    if !matrix.to_cols_array().iter().all(|c| c.is_finite()) {
        return Err(invalid("the placement is not a finite transform"));
    }
    let mut over = RenderOverride::default();
    if let Some(tint) = number_list::<4>(entry, "tint")? {
        if tint.iter().any(|c| !(0.0..=1.0).contains(c)) {
            return Err(invalid("`tint` components must be from 0 to 1"));
        }
        over.tint = Some(tint);
    }
    over.alpha = unit_number(entry, "alpha")?;
    over.xray = match entry.get("xray").filter(|v| !v.is_null()) {
        None => false,
        Some(value) => value
            .as_bool()
            .ok_or_else(|| invalid("`xray` must be a boolean"))?,
    };
    Ok(Placement {
        node,
        part: index(entry, "part")?,
        space,
        matrix,
        over,
    })
}

pub(crate) fn parse_placements(params: &Value) -> Result<Vec<Placement>, RpcError> {
    let Some(value) = params.get("placements").filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let list = value
        .as_array()
        .ok_or_else(|| RpcError::wrong_type("placements", "a list of placement objects"))?;
    if list.len() > MAX_PLACEMENTS {
        return Err(invalid(format!("at most {MAX_PLACEMENTS} placements per call")));
    }
    list.iter().map(parse_placement).collect()
}

/// One drawn part: its position on the stage and where it comes from.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Drawn {
    /// glTF node index.
    pub(crate) node: usize,
    /// Part ordinal within the node.
    pub(crate) part: usize,
    /// A placement request moved or overrode this part.
    pub(crate) placed: bool,
    /// The placement matrix (model space).
    pub(crate) matrix: Mat4,
    /// The per-part render override.
    pub(crate) over: RenderOverride,
}

/// The drawn parts of `view` in stage order (nodes in glTF node order, parts in material order),
/// each with the placement and override the requests give it. A later request replaces an earlier
/// one for the same part.
pub(crate) fn plan(view: &LoadedModelNodes, requests: &[Placement]) -> Result<Vec<Drawn>, RpcError> {
    let mut drawn: Vec<Drawn> = Vec::new();
    let hull_only = view.triangles() == 0 && view.collision_triangles() > 0;
    // The loader lists nodes in bake order (last root first); object keys follow glTF node index instead.
    let mut nodes: Vec<_> = view.nodes.iter().collect();
    nodes.sort_by_key(|node| node.index);
    for node in nodes {
        if (!hull_only && node.kind == ModelNodeKind::Collision) || node.filtered {
            continue;
        }
        for part in 0..node.parts.len() {
            drawn.push(Drawn {
                node: node.index,
                part,
                placed: false,
                matrix: Mat4::IDENTITY,
                over: RenderOverride::default(),
            });
        }
    }
    for request in requests {
        let node = view.node(request.node).ok_or_else(|| {
            with_reason(
                RpcError::invalid_params(format!("node {} is not in the default scene", request.node)),
                REASON_NODE_NOT_IN_SCENE,
            )
        })?;
        let matrix = match request.space {
            Space::Model => request.matrix,
            Space::Node => {
                let det = node.world.determinant();
                if !det.is_finite() || det.abs() < 1e-12 {
                    return Err(invalid(format!(
                        "node {} has a degenerate transform; use `space` model",
                        request.node
                    )));
                }
                let composed = node.world * request.matrix * node.world.inverse();
                if !composed.to_cols_array().iter().all(|c| c.is_finite()) {
                    return Err(invalid("the placement is not a finite transform"));
                }
                composed
            }
        };
        let mut hit = false;
        for entry in drawn
            .iter_mut()
            .filter(|d| d.node == request.node && request.part.is_none_or(|part| part == d.part))
        {
            hit = true;
            entry.placed = true;
            entry.matrix = matrix;
            entry.over = request.over;
        }
        if !hit {
            let drawable = (hull_only || node.kind != ModelNodeKind::Collision) && !node.filtered;
            let (message, reason) = match request.part {
                Some(part) if drawable && node.parts.get(part).is_none() && !node.parts.is_empty() => (
                    format!(
                        "node {} has {} part(s), none at {part}",
                        request.node,
                        node.parts.len()
                    ),
                    REASON_PART_NOT_IN_NODE,
                ),
                _ => (
                    format!("node {} draws no geometry", request.node),
                    REASON_NODE_HAS_NO_GEOMETRY,
                ),
            };
            return Err(with_reason(RpcError::invalid_params(message), reason));
        }
    }
    Ok(drawn)
}

/// The stage parts for `drawn`, one per entry and in its order: each entry's geometry is looked up
/// by its glTF node index and part ordinal, so slot `i` draws (and picks as) `drawn[i]` whatever
/// order the loader lists nodes in.
pub(crate) fn placed_parts<'a>(view: &'a LoadedModelNodes, drawn: &[Drawn]) -> Vec<PlacedPart<'a>> {
    drawn
        .iter()
        .filter_map(|d| {
            let part = &view.node(d.node)?.parts.get(d.part)?.part;
            Some(PlacedPart::new(part, d.matrix).with_override(d.over))
        })
        .collect()
}

fn override_json(over: &RenderOverride) -> Value {
    json!({
        "tint": over.tint,
        "alpha": over.alpha,
        "xray": over.xray,
    })
}

fn parse_dimension(params: &Value, key: &str, default: u64) -> Result<u32, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(default as u32),
        Some(value) => value
            .as_u64()
            .map(|n| n.clamp(16, 2048) as u32)
            .ok_or_else(|| RpcError::wrong_type(key, "a whole number (16 to 2048)")),
    }
}

fn loaded_map_json(map: &LoadedMapReport) -> Value {
    json!({
        "material": map.material,
        "material_index": map.material_index,
        "slot": map.slot.name(),
        "requested": map.requested,
        "bound": map.bound,
        "status": map.status.as_str(),
        "size": map.size,
        "image": map.image,
        "used": map.used,
        "reason": map.reason,
    })
}

fn opt_finite(params: &Value, key: &str) -> Result<Option<f32>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_f64()
            .and_then(finite)
            .map(Some)
            .ok_or_else(|| RpcError::wrong_type(key, "a finite number")),
    }
}

fn parse_debug_view(params: &Value) -> Result<(String, DebugViewMode), RpcError> {
    let name = match params.get("debug_view") {
        None | Some(Value::Null) => "lit",
        Some(value) => value
            .as_str()
            .ok_or_else(|| RpcError::wrong_type("debug_view", "a debug view name"))?,
    };
    let tile_m = opt_finite(params, "tile_m")?;
    let target_px_per_m = opt_finite(params, "target_px_per_m")?;
    let tolerance = opt_finite(params, "tolerance")?;
    let mode = DebugView::mode_from_params(name, tile_m, target_px_per_m, tolerance)
        .filter(|&mode| is_stage_debug_view_supported(mode))
        .ok_or_else(|| {
            with_reason(
                RpcError::invalid_params(format!(
                    "unsupported debug_view `{name}` (lit, uv_checker, texel_density, normals, \
                     material_id, wireframe, unlit, base_color, roughness, metallic, \
                     ambient_occlusion, overdraw, mip_level, matcap)"
                )),
                REASON_DEBUG_VIEW_UNSUPPORTED,
            )
        })?;
    Ok((name.to_string(), mode))
}

/// `editor.model_preview`.
fn model_preview(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path = params
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("`path` is required"))?;
    let _span = tracing::info_span!(target: "regia_editor", "editor_model_preview", path).entered();
    let lod = match params.get("lod") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .and_then(|level| u32::try_from(level).ok())
                .ok_or_else(|| RpcError::wrong_type("lod", "a whole number (the LOD level to keep)"))?,
        ),
    };
    let float = |key: &str, default: f64| -> Result<f32, RpcError> {
        match params.get(key) {
            None | Some(Value::Null) => Ok(default as f32),
            Some(value) => value
                .as_f64()
                .and_then(finite)
                .ok_or_else(|| RpcError::wrong_type(key, "a finite number")),
        }
    };
    let (yaw, pitch) = (float("yaw", 0.6)?, float("pitch", 0.35)?);
    let pad = float("pad", 0.0)?.max(0.0);
    let size = [
        parse_dimension(params, "width", 320)?,
        parse_dimension(params, "height", 240)?,
    ];
    let (debug_view_name, debug_view) = parse_debug_view(params)?;
    let requests = parse_placements(params)?;

    let full = crate::mesh_source::agent_asset_path(world, "path", path)?;
    let keep = move |name: &str| {
        lod.is_none_or(|level| regia_asset_pipeline::parse_lod_name(name).is_none_or(|(_, l)| l == level))
    };
    let view = load_gltf_model_nodes(
        &full,
        &Arc::new(CpuMaterial::default()),
        &keep,
        GltfLoadOptions {
            keep_collision_nodes: true,
        },
    )
    .map_err(|err| {
        with_reason(
            RpcError::not_found(
                err,
                "check the path; glTF/GLB with triangles in its default scene",
            ),
            REASON_MODEL_LOAD_FAILED,
        )
    })?;
    let drawn = plan(&view, &requests)?;

    let placed = placed_parts(&view, &drawn);
    let bounds = (view.aabb_min - Vec3::splat(pad), view.aabb_max + Vec3::splat(pad));
    if !bounds.0.is_finite() || !bounds.1.is_finite() {
        return Err(RpcError::invalid_params(
            "`pad` is too large for the model bounds",
        ));
    }
    let device = crate::agent_ext::viewport_device(world)?;
    let image = crate::asset_viewer::render_placed_part_overrides_debug(
        &device,
        &placed,
        bounds,
        yaw,
        pitch,
        size,
        &crate::preview_scene::PreviewContext::default(),
        debug_view,
    )
    .ok_or_else(|| {
        with_reason(
            RpcError::internal("preview render failed"),
            REASON_PREVIEW_RENDER_FAILED,
        )
    })?;
    let png = crate::render::viewport_png_base64(&image).map_err(RpcError::internal)?;
    let objects: Vec<Value> = drawn
        .iter()
        .enumerate()
        .map(|(slot, d)| {
            json!({
                "object_key": placed_part_object_key(slot),
                "node": d.node,
                "part": d.part,
                "placed": d.placed,
                "override": override_json(&d.over),
            })
        })
        .collect();
    let loaded_maps: Vec<Value> = view.loaded_maps().iter().map(loaded_map_json).collect();
    Ok(json!({
        "path": path,
        "width": image.width(),
        "height": image.height(),
        "mime": "image/png",
        "png_base64": png,
        "debug_view": debug_view_name,
        "bounds": {
            "min": [bounds.0.x, bounds.0.y, bounds.0.z],
            "max": [bounds.1.x, bounds.1.y, bounds.1.z],
        },
        "objects": objects,
        "loaded_maps": loaded_maps,
    }))
}

/// The model-preview agent surface.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.model_preview",
            tool: "model_preview",
            description: "A glTF/GLB on the viewer stage as a PNG, with a placement (translate, rotate, \
            scale) and a tint, ghost or x-ray per node part, plus optional renderer debug views \
            (uv_checker, texel_density, normals, material_id, wireframe, unlit, base_color, roughness, \
            metallic, ambient_occlusion, overdraw, mip_level) and truthful loader-side map binding \
            reporting (`loaded_maps`). Explode, hinge and select edits change matrices and per-instance \
            overrides only: no material or texture is copied or uploaded. The camera frames the authored \
            bounds (plus `pad`), so a moved part can leave the frame. `objects` lists every drawn part \
            with its stable object key (stage order: node index, then part ordinal). Reasons: \
            model_load_failed, node_not_in_scene, node_has_no_geometry, part_not_in_node, \
            placement_invalid, preview_render_failed, debug_view_unsupported.",
            params: &[
                ParamSchema {
                    name: "path",
                    kind: "string",
                    required: true,
                    description: "Project-relative path of the .glb/.gltf.",
                },
                ParamSchema {
                    name: "placements",
                    kind: "array",
                    required: false,
                    description: "Objects { node, part?, space?, translate?, rotate?, scale?, tint?, alpha?, xray? }. \
                    `node` is the glTF node index, `part` the part ordinal in the node (omitted: every part). \
                    `space` is `model` (default: move and turn about the model origin) or `node` (turn about \
                    the node's own origin). `translate` is meters, `rotate` XYZ Euler degrees, `scale` a number \
                    or three. `tint` is a linear RGBA multiplier from 0 to 1, `alpha` the ghost coverage from \
                    0 to 1, `xray` draws it over everything. A later entry replaces an earlier one for the \
                    same part. Unlisted parts draw as authored.",
                },
                ParamSchema {
                    name: "lod",
                    kind: "integer",
                    required: false,
                    description: "Keep only this level of `<name>_LOD<n>` nodes. Default: every level.",
                },
                ParamSchema {
                    name: "yaw",
                    kind: "number",
                    required: false,
                    description: "Orbit yaw, radians. Default 0.6.",
                },
                ParamSchema {
                    name: "pitch",
                    kind: "number",
                    required: false,
                    description: "Orbit pitch, radians. Default 0.35.",
                },
                ParamSchema {
                    name: "pad",
                    kind: "number",
                    required: false,
                    description: "Meters added around the authored bounds when framing. Default 0.",
                },
                ParamSchema {
                    name: "width",
                    kind: "integer",
                    required: false,
                    description: "Image width, 16 to 2048. Default 320.",
                },
                ParamSchema {
                    name: "height",
                    kind: "integer",
                    required: false,
                    description: "Image height, 16 to 2048. Default 240.",
                },
                ParamSchema {
                    name: "debug_view",
                    kind: "string",
                    required: false,
                    description: "Stage debug view mode: lit (default), uv_checker, texel_density, normals, \
                    material_id, wireframe, unlit, base_color, roughness, metallic, ambient_occlusion, \
                    overdraw, or mip_level.",
                },
                ParamSchema {
                    name: "tile_m",
                    kind: "number",
                    required: false,
                    description: "Checker cell size in meters for `debug_view: uv_checker` (<= 0 uses plain UV space). Default 0.25.",
                },
                ParamSchema {
                    name: "target_px_per_m",
                    kind: "number",
                    required: false,
                    description: "Target texel density in pixels per meter for `debug_view: texel_density`. Default 512.",
                },
                ParamSchema {
                    name: "tolerance",
                    kind: "number",
                    required: false,
                    description: "Relative tolerance band for `debug_view: texel_density` (0.1 = +-10 %). Default 0.1.",
                },
            ],
            result: "{ path, width, height, mime, png_base64, debug_view, bounds: { min, max }, objects: \
            [{ object_key, node, part, placed, override: { tint, alpha, xray } }], loaded_maps: \
            [{ material, material_index, slot, requested, bound, status, size, image, used, reason }] }",
            mutating: false,
            permission: Permission::Read,
        },
        model_preview as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn placement(value: Value) -> Result<Placement, RpcError> {
        parse_placement(&value)
    }

    fn reason(error: &RpcError) -> Option<&str> {
        error
            .data
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
    }

    #[test]
    fn a_placement_parses_translate_rotate_scale_and_override() {
        let p = placement(json!({
            "node": 3, "part": 1, "translate": [1, 2, 3], "scale": 2,
            "tint": [1, 0.5, 0.5, 1], "alpha": 0.5, "xray": true,
        }))
        .expect("valid");
        assert_eq!((p.node, p.part, p.space), (3, Some(1), Space::Model));
        assert_eq!(p.matrix.transform_point3(Vec3::ONE), Vec3::new(3.0, 4.0, 5.0));
        assert_eq!(p.over.tint, Some([1.0, 0.5, 0.5, 1.0]));
        assert_eq!(p.over.alpha, Some(0.5));
        assert!(p.over.xray);
    }

    #[test]
    fn a_quarter_turn_rotates_about_the_named_axis() {
        let p = placement(json!({ "node": 0, "rotate": [0, 90, 0] })).expect("valid");
        let turned = p.matrix.transform_point3(Vec3::X);
        assert!((turned - Vec3::new(0.0, 0.0, -1.0)).length() < 1e-5, "{turned:?}");
    }

    #[test]
    fn malformed_placements_name_placement_invalid() {
        for bad in [
            json!({}),
            json!({ "node": -1 }),
            json!({ "node": 0, "translate": [1, 2] }),
            json!({ "node": 0, "translate": [1, 2, "x"] }),
            json!({ "node": 0, "tint": [2, 0, 0, 1] }),
            json!({ "node": 0, "alpha": 1.5 }),
            json!({ "node": 0, "xray": "yes" }),
            json!({ "node": 0, "space": "world" }),
            json!({ "node": 0, "scal": 2 }),
            json!({ "node": 0, "scale": [1, 2] }),
            json!(7),
        ] {
            let error = placement(bad.clone()).expect_err("refused");
            assert_eq!(reason(&error), Some(REASON_PLACEMENT_INVALID), "{bad}");
        }
    }

    #[test]
    fn an_identity_placement_without_override_keeps_the_part_as_authored() {
        let p = placement(json!({ "node": 0 })).expect("valid");
        assert_eq!(p.matrix, Mat4::IDENTITY);
        assert!(p.over.is_identity());
    }

    #[test]
    fn node_space_rejects_non_finite_node_world_matrix() {
        let dir = regia_test_utils::unique_temp_dir("model-preview-nan-world");
        std::fs::create_dir_all(&dir).expect("temp dir");
        let tri: [f32; 9] = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0];
        let bin: Vec<u8> = tri.iter().flat_map(|v| v.to_le_bytes()).collect();
        let gltf = json!({
            "asset": { "version": "2.0" },
            "scene": 0,
            "scenes": [{ "nodes": [0] }],
            "nodes": [{ "name": "Tri", "mesh": 0 }],
            "meshes": [{ "primitives": [{ "attributes": { "POSITION": 0 } }] }],
            "buffers": [{ "byteLength": bin.len(), "uri": "tri.bin" }],
            "bufferViews": [{ "buffer": 0, "byteOffset": 0, "byteLength": bin.len() }],
            "accessors": [{
                "bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3",
                "min": [0.0, 0.0, 0.0], "max": [1.0, 1.0, 0.0]
            }]
        });
        std::fs::write(dir.join("tri.bin"), &bin).expect("bin");
        let path = dir.join("tri.gltf");
        std::fs::write(&path, serde_json::to_vec(&gltf).expect("json")).expect("gltf");
        let mut view = load_gltf_model_nodes(
            &path,
            &Arc::new(CpuMaterial::default()),
            &|_| true,
            GltfLoadOptions::default(),
        )
        .expect("load");
        view.nodes[0].world = Mat4::from_cols_array(&[f32::NAN; 16]);
        let req = placement(json!({ "node": 0, "space": "node", "rotate": [0, 90, 0] })).expect("valid");
        let err = plan(&view, &[req]).expect_err("NaN world matrix must be refused");
        assert_eq!(reason(&err), Some(REASON_PLACEMENT_INVALID));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_pairs_each_drawn_entry_with_its_own_node_part_across_multi_root_order() {
        let dir = regia_test_utils::unique_temp_dir("model-preview-multi-root-plan");
        std::fs::create_dir_all(&dir).expect("temp dir");
        let tri: [f32; 9] = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0];
        let bin: Vec<u8> = tri.iter().flat_map(|v| v.to_le_bytes()).collect();
        // Node 0 has two material parts (MatA, MatB); node 1 has one part (MatC).
        // Because the scene lists roots [0, 1], `view.nodes` is in reverse bake order [1, 0].
        let gltf = json!({
            "asset": { "version": "2.0" },
            "scene": 0,
            "scenes": [{ "nodes": [0, 1] }],
            "nodes": [
                { "name": "Body", "mesh": 0 },
                { "name": "Wheel", "mesh": 1 }
            ],
            "materials": [
                { "name": "MatA" },
                { "name": "MatB" },
                { "name": "MatC" }
            ],
            "meshes": [
                { "primitives": [
                    { "attributes": { "POSITION": 0 }, "material": 0 },
                    { "attributes": { "POSITION": 0 }, "material": 1 }
                ]},
                { "primitives": [
                    { "attributes": { "POSITION": 0 }, "material": 2 }
                ]}
            ],
            "buffers": [{ "byteLength": bin.len(), "uri": "tri.bin" }],
            "bufferViews": [{ "buffer": 0, "byteOffset": 0, "byteLength": bin.len() }],
            "accessors": [{
                "bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3",
                "min": [0.0, 0.0, 0.0], "max": [1.0, 1.0, 0.0]
            }]
        });
        std::fs::write(dir.join("tri.bin"), &bin).expect("bin");
        let path = dir.join("multi.gltf");
        std::fs::write(&path, serde_json::to_vec(&gltf).expect("json")).expect("gltf");
        let view = load_gltf_model_nodes(
            &path,
            &Arc::new(CpuMaterial::default()),
            &|_| true,
            GltfLoadOptions::default(),
        )
        .expect("load");
        // Confirm the loader actually reversed the roots.
        assert_eq!(view.nodes[0].index, 1);
        assert_eq!(view.nodes[1].index, 0);

        let req = placement(json!({ "node": 1, "tint": [1.0, 0.2, 0.2, 1.0] })).expect("valid");
        let drawn = plan(&view, &[req]).expect("plan");
        assert_eq!(drawn.len(), 3);
        // Each drawn entry resolves through its node and part index, the lookup `placed_parts` uses.
        let material = |d: &Drawn| {
            view.node(d.node).expect("node").parts[d.part]
                .part
                .material_name
                .clone()
        };
        assert_eq!(placed_parts(&view, &drawn).len(), 3);
        assert_eq!(
            (drawn[0].node, drawn[0].part, material(&drawn[0]).as_str()),
            (0, 0, "MatA")
        );
        assert_eq!(
            (drawn[1].node, drawn[1].part, material(&drawn[1]).as_str()),
            (0, 1, "MatB")
        );
        assert_eq!(
            (drawn[2].node, drawn[2].part, material(&drawn[2]).as_str()),
            (1, 0, "MatC")
        );
        assert!(drawn[0].over.is_identity());
        assert!(drawn[1].over.is_identity());
        assert_eq!(drawn[2].over.tint, Some([1.0, 0.2, 0.2, 1.0]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_dimension_refuses_non_integer_values() {
        assert_eq!(parse_dimension(&json!({}), "width", 320).expect("default"), 320);
        assert_eq!(
            parse_dimension(&json!({ "width": null }), "width", 320).expect("null"),
            320
        );
        assert_eq!(
            parse_dimension(&json!({ "width": 8 }), "width", 320).expect("clamp low"),
            16
        );
        assert_eq!(
            parse_dimension(&json!({ "width": 9999 }), "width", 320).expect("clamp high"),
            2048
        );
        for bad in [
            json!({ "width": "big" }),
            json!({ "width": -10 }),
            json!({ "width": 1.5 }),
        ] {
            assert!(parse_dimension(&bad, "width", 320).is_err(), "{bad}");
        }
    }

    #[test]
    fn debug_view_parses_supported_modes_and_rejects_unsupported_ones() {
        assert_eq!(
            parse_debug_view(&json!({})).expect("default"),
            ("lit".to_string(), DebugViewMode::Lit)
        );
        assert_eq!(
            parse_debug_view(&json!({ "debug_view": "normals" })).expect("normals"),
            ("normals".to_string(), DebugViewMode::Normals)
        );
        assert_eq!(
            parse_debug_view(&json!({ "debug_view": "uv_checker", "tile_m": 0.5 })).expect("uv"),
            ("uv_checker".to_string(), DebugViewMode::UvChecker { tile_m: 0.5 })
        );
        assert_eq!(
            parse_debug_view(&json!({
                "debug_view": "texel_density",
                "target_px_per_m": 256.0,
                "tolerance": 0.2
            }))
            .expect("density"),
            (
                "texel_density".to_string(),
                DebugViewMode::TexelDensity {
                    target_px_per_m: 256.0,
                    tolerance: 0.2,
                }
            )
        );
        for bad in ["bogus", "cloud_shadow_map", "lightmap_only"] {
            let err = parse_debug_view(&json!({ "debug_view": bad })).expect_err("refused");
            assert_eq!(reason(&err), Some(REASON_DEBUG_VIEW_UNSUPPORTED), "{bad}");
        }
    }
}
