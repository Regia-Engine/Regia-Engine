// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol surface for the UV editor (`book/agents/uv-editor.md`, ADR-14250, ADR-14893):
//!
//! - `editor.uv_open`: open a `.model.ron` editable or `.glb`/`.gltf` read-only in the UV editor,
//!   or convert a read-only mesh into an editable model document.
//! - `editor.uv_status`: inspect UV channels, islands, seams, view state and checker preview.
//! - `editor.uv_stats`: compute per-channel island count, overlap area, stretch, tiles and bowties.
//! - `editor.uv_view`: update 2D UV view state, active channel, selection and 3D checker preview
//!   (view state only — never pushes an undo entry).
//! - `editor.uv_channel`: add, copy, delete or set-render a UV channel as one undo step.
//! - `editor.uv_edit`: mark/clear seams, cut/sew seams, split triangles/bowties, auto unwrap
//!   (`fast`/`foil`/`angle`/`conformal`), keep-seams unwrap, project (`planar`/`box`/`cylinder`), pack
//!   (`repack`/`fit`/`stack`), align, distribute, straighten, transform or set UVs as one undo step.
//! - `editor.uv_save`: save the open model document to `.model.ron` v2 atomically (all UV channels
//!   and seams).
//! - `editor.preview_material`: set or clear per-entity editor-only UV preview overrides
//!   (`original`, `checker`, `texture`, `clear_all`) in the 3D level viewport.

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::modeling::ModelingDocument;

use super::{
    DEFAULT_UNWRAP_ANGLE_DEG, DEFAULT_UV_MARGIN, EntityUvPreviewMode, MAX_GRID_SUBDIVISIONS, MAX_UV_ZOOM,
    MIN_GRID_SUBDIVISIONS, MIN_PROJECTION_SCALE, MIN_UV_ZOOM, PackExtendedOptions, PackMode, ProjectionFrame,
    ProjectionGizmoHandle, UnwrapMethod, UvAlign, UvAlignAnchor, UvChannelInit, UvDistribute, UvEditorState,
    UvError, UvPivotMode, UvProjectMode, UvSelectMode, UvTransformOptions, UvTransformParams, codes, ops,
    tools,
};

const HINT: &str = "See book/agents/uv-editor.md";

fn refused(code: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, HINT)
}

fn from_uv(err: UvError) -> RpcError {
    refused(err.code, err.message)
}

fn invalid(message: impl Into<String>) -> RpcError {
    refused(codes::INVALID_INPUT, message)
}

fn opt_str<'a>(p: &'a Value, key: &str) -> Result<Option<&'a str>, RpcError> {
    match p.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(invalid(format!("`{key}` must be a string"))),
    }
}

fn opt_bool(p: &Value, key: &str) -> Result<Option<bool>, RpcError> {
    match p.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(invalid(format!("`{key}` must be a boolean"))),
    }
}

fn opt_usize(p: &Value, key: &str) -> Result<Option<usize>, RpcError> {
    match p.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| invalid(format!("`{key}` must be a non-negative integer"))),
    }
}

fn opt_u32(p: &Value, key: &str) -> Result<Option<u32>, RpcError> {
    match p.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| invalid(format!("`{key}` must be a non-negative integer"))),
    }
}

fn opt_f32(p: &Value, key: &str) -> Result<Option<f32>, RpcError> {
    match p.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let Some(n) = v.as_f64() else {
                return Err(invalid(format!("`{key}` must be a number")));
            };
            let f = n as f32;
            if !f.is_finite() {
                return Err(invalid(format!("`{key}` must be finite")));
            }
            Ok(Some(f))
        }
    }
}

fn opt_vec2(p: &Value, key: &str) -> Result<Option<[f32; 2]>, RpcError> {
    let Some(v) = p.get(key).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let Some(arr) = v.as_array() else {
        return Err(invalid(format!("`{key}` must be a [u, v] array")));
    };
    if arr.len() != 2 {
        return Err(invalid(format!("`{key}` must have 2 elements")));
    }
    let mut out = [0.0f32; 2];
    for (slot, item) in out.iter_mut().zip(arr.iter()) {
        let Some(n) = item.as_f64() else {
            return Err(invalid(format!("`{key}` elements must be numbers")));
        };
        let f = n as f32;
        if !f.is_finite() {
            return Err(invalid(format!("`{key}` elements must be finite")));
        }
        *slot = f;
    }
    Ok(Some(out))
}

fn opt_vec3(p: &Value, key: &str) -> Result<Option<[f32; 3]>, RpcError> {
    let Some(v) = p.get(key).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let Some(arr) = v.as_array() else {
        return Err(invalid(format!("`{key}` must be a [x, y, z] array")));
    };
    if arr.len() != 3 {
        return Err(invalid(format!("`{key}` must have 3 elements")));
    }
    let mut out = [0.0f32; 3];
    for (slot, item) in out.iter_mut().zip(arr.iter()) {
        let Some(n) = item.as_f64() else {
            return Err(invalid(format!("`{key}` elements must be numbers")));
        };
        let f = n as f32;
        if !f.is_finite() {
            return Err(invalid(format!("`{key}` elements must be finite")));
        }
        *slot = f;
    }
    Ok(Some(out))
}

fn opt_u32_list(p: &Value, key: &str) -> Result<Option<Vec<u32>>, RpcError> {
    let Some(v) = p.get(key).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let Some(arr) = v.as_array() else {
        return Err(invalid(format!("`{key}` must be an array of integers")));
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let idx = item
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| invalid(format!("`{key}` elements must be non-negative integers")))?;
        out.push(idx);
    }
    Ok(Some(out))
}

fn opt_usize_list(p: &Value, key: &str) -> Result<Option<Vec<usize>>, RpcError> {
    let Some(v) = p.get(key).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let Some(arr) = v.as_array() else {
        return Err(invalid(format!("`{key}` must be an array of integers")));
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let idx = item
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| invalid(format!("`{key}` elements must be non-negative integers")))?;
        out.push(idx);
    }
    Ok(Some(out))
}

fn opt_edges(p: &Value, key: &str) -> Result<Option<Vec<(u32, u32)>>, RpcError> {
    let Some(v) = p.get(key).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let Some(arr) = v.as_array() else {
        return Err(invalid(format!("`{key}` must be an array of [a, b] edge pairs")));
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(pair) = item.as_array() else {
            return Err(invalid(format!("`{key}` entries must be [a, b] arrays")));
        };
        if pair.len() != 2 {
            return Err(invalid(format!("`{key}` entries must have 2 vertex indices")));
        }
        let a = pair[0]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| invalid(format!("`{key}` indices must be non-negative integers")))?;
        let b = pair[1]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| invalid(format!("`{key}` indices must be non-negative integers")))?;
        out.push((a, b));
    }
    Ok(Some(out))
}

fn opt_uv_list(p: &Value, key: &str) -> Result<Option<Vec<[f32; 2]>>, RpcError> {
    let Some(v) = p.get(key).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let Some(arr) = v.as_array() else {
        return Err(invalid(format!("`{key}` must be an array of [u, v] pairs")));
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(pair) = item.as_array() else {
            return Err(invalid(format!("`{key}` entries must be [u, v] arrays")));
        };
        if pair.len() != 2 {
            return Err(invalid(format!("`{key}` entries must have 2 numbers")));
        }
        let u = pair[0]
            .as_f64()
            .map(|n| n as f32)
            .filter(|f| f.is_finite())
            .ok_or_else(|| invalid(format!("`{key}` coordinates must be finite numbers")))?;
        let v = pair[1]
            .as_f64()
            .map(|n| n as f32)
            .filter(|f| f.is_finite())
            .ok_or_else(|| invalid(format!("`{key}` coordinates must be finite numbers")))?;
        out.push([u, v]);
    }
    Ok(Some(out))
}

fn view_json(state: &UvEditorState) -> Value {
    json!({
        "center": state.view.center,
        "zoom": state.view.zoom,
        "grid_subdivisions": state.view.grid_subdivisions,
        "show_grid": state.view.show_grid,
        "show_rulers": state.view.show_rulers,
        "snap_to_grid": state.view.snap_to_grid,
        "show_seams": state.view.show_seams,
        "show_checker_backdrop": state.view.show_checker_backdrop,
        "show_stretch": state.view.show_stretch,
        "show_overlap": state.view.show_overlap,
        "tile_background": state.view.tile_background,
        "background_texture": state.view.background_texture,
    })
}

fn selection_json(state: &UvEditorState) -> Value {
    json!({
        "mode": state.selection.mode.id(),
        "vertices": state.selection.vertices.iter().copied().collect::<Vec<_>>(),
        "edges": state.selection.edges.iter().map(|&(a, b)| [a, b]).collect::<Vec<_>>(),
        "triangles": state.selection.triangles.iter().copied().collect::<Vec<_>>(),
        "islands": state.selection.islands.iter().copied().collect::<Vec<_>>(),
    })
}

fn projection_gizmo_json(state: &UvEditorState) -> Value {
    let g = &state.projection_gizmo;
    json!({
        "active": g.active,
        "mode": g.mode.id(),
        "channel": g.channel,
        "origin": g.frame.origin,
        "rotation": g.frame.euler_deg,
        "scale": g.frame.scale,
        "fit": g.fit,
        "hover_handle": g.hover_handle.map(ProjectionGizmoHandle::id),
        "active_handle": g.active_handle.map(ProjectionGizmoHandle::id),
    })
}

/// Inspects the open model document's UV channels, islands, seams, checker preview and 2D view
/// (`editor.uv_status`).
///
/// # Errors
///
/// `uv_no_document`, `uv_invalid_channel`.
pub fn status(world: &World, channel: Option<usize>) -> Result<Value, RpcError> {
    let doc = world
        .get_resource::<ModelingDocument>()
        .ok_or_else(|| from_uv(UvError::no_document()))?;
    let state = world.get_resource::<UvEditorState>().cloned().unwrap_or_default();
    let count = doc.uv_channel_count();
    let inspect_ch = match channel {
        Some(c) => {
            if c >= count {
                return Err(from_uv(UvError::invalid_channel(c, count)));
            }
            Some(c)
        }
        None => (count > 0).then_some(state.active_channel.min(count - 1)),
    };
    let channels: Vec<Value> = (0..count)
        .filter_map(|i| {
            let uvs = doc.uv_channel(i)?;
            let s = ops::channel_summary(doc.mesh(), uvs, i);
            Some(json!({
                "index": s.index,
                "vertices": s.vertices,
                "islands": s.islands,
                "bounds": [s.bounds_min[0], s.bounds_min[1], s.bounds_max[0], s.bounds_max[1]],
                "coverage": s.coverage,
                "flipped_triangles": s.flipped_triangles,
                "mean_texel_density": s.mean_texel_density,
            }))
        })
        .collect();
    let islands: Vec<Value> = inspect_ch
        .and_then(|c| doc.uv_channel(c))
        .map(|uvs| {
            ops::find_islands(doc.mesh(), uvs)
                .into_iter()
                .map(|isl| {
                    json!({
                        "id": isl.id,
                        "triangles": isl.triangles,
                        "vertices": isl.vertices,
                        "bounds": [isl.bounds_min[0], isl.bounds_min[1], isl.bounds_max[0], isl.bounds_max[1]],
                        "area_uv": isl.area_uv,
                        "area_3d": isl.area_3d,
                        "flipped": isl.flipped,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let seams: Vec<[u32; 2]> = doc.uv_seams().iter().map(|&(a, b)| [a, b]).collect();
    Ok(json!({
        "doc": doc.identity(),
        "document_path": doc.document_path(),
        "open": state.open,
        "read_only": state.read_only,
        "active_channel": state.active_channel,
        "channel_count": count,
        "channels": channels,
        "seams": seams,
        "seam_count": seams.len(),
        "checker_preview": state.checker_preview,
        "checker_tiles": state.checker_tiles,
        "view": view_json(&state),
        "selection": selection_json(&state),
        "projection_gizmo": projection_gizmo_json(&state),
        "islands": islands,
        "last_warning": state.last_warning,
    }))
}

fn status_method(world: &mut World, p: &Value) -> Result<Value, RpcError> {
    let ch = opt_usize(p, "channel")?;
    status(world, ch)
}

fn view_method(world: &mut World, p: &Value) -> Result<Value, RpcError> {
    let open = opt_bool(p, "open")?;
    let active_channel = opt_usize(p, "active_channel")?;
    let checker_preview = opt_bool(p, "checker_preview")?;
    let checker_tiles = opt_f32(p, "checker_tiles")?;
    let center = opt_vec2(p, "center")?;
    let zoom = opt_f32(p, "zoom")?;
    let grid_subdivisions = opt_u32(p, "grid_subdivisions")?;
    let show_grid = opt_bool(p, "show_grid")?;
    let show_rulers = opt_bool(p, "show_rulers")?;
    let snap_to_grid = opt_bool(p, "snap_to_grid")?;
    let show_seams = opt_bool(p, "show_seams")?;
    let show_checker_backdrop = opt_bool(p, "show_checker_backdrop")?;
    let show_stretch = opt_bool(p, "show_stretch")?;
    let show_overlap = opt_bool(p, "show_overlap")?;
    let tile_background = opt_bool(p, "tile_background")?;
    let background_texture = opt_str(p, "background_texture")?.map(str::to_owned);
    let select_mode = opt_str(p, "select_mode")?;
    let select_vertices = opt_u32_list(p, "select_vertices")?;
    let select_edges = opt_edges(p, "select_edges")?;
    let select_triangles = opt_u32_list(p, "select_triangles")?;
    let select_islands = opt_usize_list(p, "select_islands")?;
    let clear_selection = opt_bool(p, "clear_selection")?.unwrap_or(false);
    let projection_gizmo = opt_bool(p, "projection_gizmo")?;
    let projection_mode = opt_str(p, "projection_mode")?;
    let projection_origin = opt_vec3(p, "projection_origin")?;
    let projection_rotation = opt_vec3(p, "projection_rotation")?;
    let projection_scale = opt_vec3(p, "projection_scale")?;
    let projection_fit = opt_bool(p, "projection_fit")?;

    let parsed_proj_mode = match projection_mode {
        None => None,
        Some(s) => Some(
            UvProjectMode::from_id(s)
                .ok_or_else(|| invalid(format!("unknown projection_mode `{s}` (planar, box or cylinder)")))?,
        ),
    };
    if let Some(sc) = projection_scale
        && sc.iter().any(|&v| v < MIN_PROJECTION_SCALE)
    {
        return Err(invalid(format!(
            "projection_scale components must be >= {MIN_PROJECTION_SCALE}"
        )));
    }

    if let Some(z) = zoom
        && !(MIN_UV_ZOOM..=MAX_UV_ZOOM).contains(&z)
    {
        return Err(invalid(format!(
            "zoom {z} must be in {MIN_UV_ZOOM}..={MAX_UV_ZOOM}"
        )));
    }
    if let Some(g) = grid_subdivisions
        && !(MIN_GRID_SUBDIVISIONS..=MAX_GRID_SUBDIVISIONS).contains(&g)
    {
        return Err(invalid(format!(
            "grid_subdivisions {g} must be in {MIN_GRID_SUBDIVISIONS}..={MAX_GRID_SUBDIVISIONS}"
        )));
    }
    let parsed_mode = match select_mode {
        None => None,
        Some(m) => Some(UvSelectMode::from_id(m).ok_or_else(|| {
            invalid(format!(
                "unknown select_mode `{m}` (vertex, edge, triangle, island or mesh)"
            ))
        })?),
    };

    if let Some(ch) = active_channel {
        super::select_channel(world, ch).map_err(from_uv)?;
    }
    if checker_preview.is_some() || checker_tiles.is_some() {
        let cur = world
            .get_resource::<UvEditorState>()
            .is_some_and(|s| s.checker_preview);
        super::set_checker_preview(world, checker_preview.unwrap_or(cur), checker_tiles).map_err(from_uv)?;
    }

    // Validate vertex / edge / triangle / island selections against the open document when provided.
    if select_vertices.is_some()
        || select_edges.is_some()
        || select_triangles.is_some()
        || select_islands.is_some()
    {
        let doc = world
            .get_resource::<ModelingDocument>()
            .ok_or_else(|| from_uv(UvError::no_document()))?;
        let v_count = doc.mesh().positions.len() as u32;
        let t_count = doc.mesh().triangles.len() as u32;
        if let Some(ref verts) = select_vertices
            && let Some(&bad) = verts.iter().find(|&&i| i >= v_count)
        {
            return Err(refused(
                codes::BAD_SELECTION,
                format!("vertex {bad} is out of range (0..{v_count})"),
            ));
        }
        if let Some(ref edges) = select_edges
            && let Some(&(a, b)) = edges.iter().find(|&&(a, b)| a >= v_count || b >= v_count)
        {
            return Err(refused(
                codes::BAD_SELECTION,
                format!("edge [{a}, {b}] is out of range (0..{v_count})"),
            ));
        }
        if let Some(ref tris) = select_triangles
            && let Some(&bad) = tris.iter().find(|&&i| i >= t_count)
        {
            return Err(refused(
                codes::BAD_SELECTION,
                format!("triangle {bad} is out of range (0..{t_count})"),
            ));
        }
        if let Some(ref isls) = select_islands {
            let ch = world
                .get_resource::<UvEditorState>()
                .map_or(0, |s| s.active_channel);
            let uvs = doc
                .uv_channel(ch)
                .ok_or_else(|| from_uv(UvError::invalid_channel(ch, doc.uv_channel_count())))?;
            let islands = ops::find_islands(doc.mesh(), uvs);
            if let Some(&bad) = isls.iter().find(|&&id| id >= islands.len()) {
                return Err(refused(
                    codes::BAD_SELECTION,
                    format!("UV island {bad} is out of range (0..{})", islands.len()),
                ));
            }
        }
    }

    let mut state = world.get_resource_or_insert_with(UvEditorState::default);
    if let Some(v) = open {
        state.open = v;
    }
    if let Some(c) = center {
        state.view.center = c;
    }
    if let Some(z) = zoom {
        state.view.zoom = z;
    }
    if let Some(g) = grid_subdivisions {
        state.view.grid_subdivisions = g;
    }
    if let Some(g) = show_grid {
        state.view.show_grid = g;
    }
    if let Some(r) = show_rulers {
        state.view.show_rulers = r;
    }
    if let Some(s) = snap_to_grid {
        state.view.snap_to_grid = s;
    }
    if let Some(s) = show_seams {
        state.view.show_seams = s;
    }
    if let Some(s) = show_checker_backdrop {
        state.view.show_checker_backdrop = s;
    }
    if let Some(s) = show_stretch {
        state.view.show_stretch = s;
    }
    if let Some(s) = show_overlap {
        state.view.show_overlap = s;
    }
    if let Some(t) = tile_background {
        state.view.tile_background = t;
    }
    if let Some(tex) = background_texture {
        state.view.background_texture = (!tex.is_empty()).then_some(tex);
    }
    if clear_selection {
        state.selection.clear();
    }
    if let Some(m) = parsed_mode {
        state.selection.mode = m;
    }
    if let Some(verts) = select_vertices {
        state.selection.vertices = verts.into_iter().collect();
    }
    if let Some(edges) = select_edges {
        state.selection.edges = edges.into_iter().map(|(a, b)| (a.min(b), a.max(b))).collect();
    }
    if let Some(tris) = select_triangles {
        state.selection.triangles = tris.into_iter().collect();
    }
    if let Some(isls) = select_islands {
        state.selection.islands = isls.into_iter().collect();
    }
    let existing_proj_mode = state.projection_gizmo.mode;
    let existing_proj_fit = state.projection_gizmo.fit;
    let _ = state;

    if let Some(active) = projection_gizmo {
        if active {
            let mode = parsed_proj_mode.unwrap_or(existing_proj_mode);
            let fit = projection_fit.unwrap_or(existing_proj_fit);
            super::open_projection_gizmo(world, mode, None, None, fit).map_err(from_uv)?;
        } else {
            super::close_projection_gizmo(world);
        }
    }
    if parsed_proj_mode.is_some()
        || projection_origin.is_some()
        || projection_rotation.is_some()
        || projection_scale.is_some()
        || projection_fit.is_some()
    {
        let mut state = world.get_resource_or_insert_with(UvEditorState::default);
        if let Some(m) = parsed_proj_mode {
            state.projection_gizmo.mode = m;
        }
        if let Some(f) = projection_fit {
            state.projection_gizmo.fit = f;
        }
        if let Some(o) = projection_origin {
            state.projection_gizmo.frame.origin = o;
        }
        if let Some(r) = projection_rotation {
            state.projection_gizmo.frame.euler_deg = r;
        }
        if let Some(sc) = projection_scale {
            state.projection_gizmo.frame.scale = sc;
        }
        state.projection_gizmo.frame.validate().map_err(from_uv)?;
    }

    let snapshot = world.get_resource::<UvEditorState>().cloned().unwrap_or_default();
    if open == Some(true) {
        crate::editor_layout::LayoutRequests::push(
            world,
            crate::editor_layout::LayoutRequest::Open(crate::shell::Panel::UvEditor),
        );
    }
    super::sync_selection_to_3d(world);
    Ok(json!({
        "open": snapshot.open,
        "active_channel": snapshot.active_channel,
        "checker_preview": snapshot.checker_preview,
        "checker_tiles": snapshot.checker_tiles,
        "view": view_json(&snapshot),
        "selection": selection_json(&snapshot),
        "projection_gizmo": projection_gizmo_json(&snapshot),
    }))
}

fn channel_method(world: &mut World, p: &Value) -> Result<Value, RpcError> {
    let op = opt_str(p, "op")?.ok_or_else(|| invalid("missing required parameter `op`"))?;
    let channel = match op {
        "add" => {
            let init = match opt_str(p, "init")? {
                None => UvChannelInit::Zero,
                Some(s) => UvChannelInit::from_id(s)
                    .ok_or_else(|| invalid(format!("unknown init `{s}` (zero, box or unwrap)")))?,
            };
            super::add_channel(world, init).map_err(from_uv)?
        }
        "copy" => {
            let source = opt_usize(p, "source")?;
            super::copy_channel(world, source).map_err(from_uv)?
        }
        "delete" => {
            let idx = opt_usize(p, "channel")?;
            super::delete_channel(world, idx).map_err(from_uv)?
        }
        "set_render" => {
            let idx = opt_usize(p, "channel")?.ok_or_else(|| invalid("set_render requires `channel`"))?;
            super::set_render_channel(world, idx).map_err(from_uv)?
        }
        other => {
            return Err(invalid(format!(
                "unknown uv_channel op `{other}` (add, copy, delete or set_render)"
            )));
        }
    };
    let count = world
        .get_resource::<ModelingDocument>()
        .map_or(0, ModelingDocument::uv_channel_count);
    let active = world
        .get_resource::<UvEditorState>()
        .map_or(0, |s| s.active_channel);
    Ok(json!({
        "op": op,
        "channel": channel,
        "channel_count": count,
        "active_channel": active,
    }))
}

fn edit_method(world: &mut World, p: &Value) -> Result<Value, RpcError> {
    let op = opt_str(p, "op")?.ok_or_else(|| invalid("missing required parameter `op`"))?;
    let channel = opt_usize(p, "channel")?;
    let report = match op {
        "mark_seams" => {
            let edges = opt_edges(p, "edges")?;
            let count = super::mark_seams(world, edges.as_deref()).map_err(from_uv)?;
            json!({ "seam_count": count })
        }
        "clear_seams" => {
            let all = opt_bool(p, "all")?.unwrap_or(false);
            let edges = opt_edges(p, "edges")?;
            let count = super::clear_seams(world, edges.as_deref(), all).map_err(from_uv)?;
            json!({ "seam_count": count })
        }
        "seams_from_islands" => {
            let count = super::seams_from_islands(world, channel).map_err(from_uv)?;
            json!({ "seam_count": count })
        }
        "auto_unwrap" => {
            let method = match opt_str(p, "method")? {
                None => UnwrapMethod::AngleBased,
                Some(s) => UnwrapMethod::from_id(s).ok_or_else(|| {
                    invalid(format!(
                        "unknown unwrap method `{s}` (angle, conformal, fast or foil)"
                    ))
                })?,
            };
            let angle = opt_f32(p, "angle_limit_deg")?.unwrap_or(DEFAULT_UNWRAP_ANGLE_DEG);
            let margin = opt_f32(p, "margin")?.unwrap_or(DEFAULT_UV_MARGIN);
            let r = super::auto_unwrap(world, channel, method, angle, margin).map_err(from_uv)?;
            json!({
                "islands": r.islands,
                "split_vertices": r.split_vertices,
                "fill_ratio": r.fill_ratio,
            })
        }
        "cut" => {
            let edges = opt_edges(p, "edges")?;
            let islands = super::cut_seams(world, channel, edges.as_deref()).map_err(from_uv)?;
            json!({ "islands": islands })
        }
        "sew" => {
            let edges = opt_edges(p, "edges")?;
            let r = super::sew_seams(world, channel, edges.as_deref()).map_err(from_uv)?;
            json!({
                "sewn_edges": r.sewn_edges,
                "islands_before": r.islands_before,
                "islands_after": r.islands_after,
                "warnings": r.warnings,
            })
        }
        "split_triangles" => {
            let tris = opt_u32_list(p, "triangles")?;
            let islands = super::split_triangles(world, channel, tris.as_deref()).map_err(from_uv)?;
            json!({ "islands": islands })
        }
        "split_bowties" => {
            let islands = opt_usize_list(p, "islands")?;
            let resolved = super::split_bowties(world, channel, islands.as_deref()).map_err(from_uv)?;
            json!({ "resolved_bowties": resolved })
        }
        "unwrap" => {
            let islands = opt_usize_list(p, "islands")?;
            let method = match opt_str(p, "method")? {
                None => UnwrapMethod::Conformal,
                Some(s) => UnwrapMethod::from_id(s).ok_or_else(|| {
                    invalid(format!(
                        "unknown unwrap method `{s}` (angle, conformal, fast or foil)"
                    ))
                })?,
            };
            let r = super::unwrap_islands(world, channel, islands.as_deref(), method).map_err(from_uv)?;
            json!({
                "islands": r.islands,
                "mean_stretch_before": r.mean_stretch_before,
                "mean_stretch_after": r.mean_stretch_after,
            })
        }
        "project" => {
            let tris = opt_u32_list(p, "triangles")?;
            let mode = match opt_str(p, "mode")? {
                None => UvProjectMode::Box,
                Some(s) => UvProjectMode::from_id(s).ok_or_else(|| {
                    invalid(format!("unknown project mode `{s}` (planar, box or cylinder)"))
                })?,
            };
            let origin = opt_vec3(p, "origin")?;
            let rotation = opt_vec3(p, "rotation")?;
            let proj_scale = opt_vec3(p, "projection_scale")?;
            let has_frame = origin.is_some() || rotation.is_some() || proj_scale.is_some();
            let fit = opt_bool(p, "fit")?.unwrap_or(!has_frame);
            if has_frame {
                let mut frame = {
                    let doc = world
                        .get_resource::<ModelingDocument>()
                        .ok_or_else(|| from_uv(UvError::no_document()))?;
                    ProjectionFrame::from_mesh_bounds(doc.mesh(), tris.as_deref())
                };
                if let Some(o) = origin {
                    frame.origin = o;
                }
                if let Some(r) = rotation {
                    frame.euler_deg = r;
                }
                if let Some(sc) = proj_scale {
                    frame.scale = sc;
                }
                let count = super::project_with_frame(world, channel, tris.as_deref(), mode, frame, fit)
                    .map_err(from_uv)?;
                json!({
                    "projected_triangles": count,
                    "mode": mode.id(),
                    "origin": frame.origin,
                    "rotation": frame.euler_deg,
                    "scale": frame.scale,
                })
            } else {
                let count = super::project(world, channel, tris.as_deref(), mode, fit).map_err(from_uv)?;
                json!({ "projected_triangles": count, "mode": mode.id() })
            }
        }
        "projection_gizmo_drag" => {
            let handle_s =
                opt_str(p, "handle")?.ok_or_else(|| invalid("projection_gizmo_drag requires `handle`"))?;
            let handle = ProjectionGizmoHandle::from_id(handle_s).ok_or_else(|| {
                invalid(format!(
                    "unknown projection gizmo handle `{handle_s}` (center, move_x, move_y, move_z, rotate_x, rotate_y, rotate_z, scale_x, scale_y or scale_z)"
                ))
            })?;
            let delta =
                opt_f32(p, "delta")?.ok_or_else(|| invalid("projection_gizmo_drag requires `delta`"))?;
            let (frame, count) =
                super::drag_projection_gizmo_handle(world, handle, delta).map_err(from_uv)?;
            json!({
                "handle": handle.id(),
                "delta": delta,
                "projected_triangles": count,
                "origin": frame.origin,
                "rotation": frame.euler_deg,
                "scale": frame.scale,
            })
        }
        "pack" => {
            let islands = opt_usize_list(p, "islands")?;
            let margin = opt_f32(p, "margin")?.unwrap_or(DEFAULT_UV_MARGIN);
            let margin_px = opt_f32(p, "margin_px")?;
            let texture_size = opt_u32(p, "texture_size")?.unwrap_or(1024);
            let rotate = opt_bool(p, "rotate")?.unwrap_or(true);
            let rescale = opt_bool(p, "rescale")?.unwrap_or(true);
            let allow_mirror = opt_bool(p, "allow_mirror")?.unwrap_or(false);
            let keep_tile = opt_bool(p, "keep_tile")?.unwrap_or(false);
            let all_if_none = opt_bool(p, "all_if_none")?.unwrap_or(true);
            let pack_mode = match opt_str(p, "pack_mode")? {
                None => PackMode::Repack,
                Some(s) => PackMode::from_id(s)
                    .ok_or_else(|| invalid(format!("unknown pack_mode `{s}` (repack, fit or stack)")))?,
            };
            let ext = super::pack_extended(
                world,
                channel,
                islands.as_deref(),
                PackExtendedOptions {
                    mode: pack_mode,
                    margin,
                    margin_px,
                    texture_size,
                    rotate,
                    rescale,
                    allow_mirror,
                    keep_tile,
                    all_if_none,
                    bounds: [0.0, 0.0, 1.0, 1.0],
                },
            )
            .map_err(from_uv)?;
            json!({
                "islands": ext.report.islands,
                "scale": ext.report.scale,
                "fill_ratio": ext.report.fill_ratio,
                "mode": pack_mode.id(),
                "tangent_flip_warning": ext.tangent_flip_warning,
            })
        }
        "align" => {
            let mode_s = opt_str(p, "mode")?.ok_or_else(|| invalid("align requires `mode`"))?;
            let mode = UvAlign::from_id(mode_s).ok_or_else(|| {
                invalid(format!(
                    "unknown align mode `{mode_s}` (left, right, center_h, bottom, top or center_v)"
                ))
            })?;
            let islands = opt_usize_list(p, "islands")?;
            let vertices = opt_u32_list(p, "vertices")?;
            let to_bounds = opt_bool(p, "to_bounds")?.unwrap_or(false);
            let anchor = match opt_str(p, "anchor")? {
                None if to_bounds => UvAlignAnchor::TileBounds,
                None | Some("selection") => UvAlignAnchor::SelectionBounds,
                Some("tile") => UvAlignAnchor::TileBounds,
                Some("last_selected") => UvAlignAnchor::LastSelected,
                Some(other) => {
                    return Err(invalid(format!(
                        "unknown align anchor `{other}` (selection, tile or last_selected)"
                    )));
                }
            };
            let moved = super::align_with_anchor(
                world,
                channel,
                islands.as_deref(),
                vertices.as_deref(),
                mode,
                anchor,
            )
            .map_err(from_uv)?;
            json!({ "moved_islands": moved })
        }
        "distribute" => {
            let mode_s = opt_str(p, "mode")?.ok_or_else(|| invalid("distribute requires `mode`"))?;
            let mode = UvDistribute::from_id(mode_s).ok_or_else(|| {
                invalid(format!(
                    "unknown distribute mode `{mode_s}` (horizontal, vertical, horizontal_centers or vertical_centers)"
                ))
            })?;
            let islands = opt_usize_list(p, "islands")?;
            let moved = super::distribute(world, channel, islands.as_deref(), mode).map_err(from_uv)?;
            json!({ "moved_islands": moved })
        }
        "straighten" => {
            let vertices =
                opt_u32_list(p, "vertices")?.ok_or_else(|| invalid("straighten requires `vertices`"))?;
            let count = super::straighten_vertices(world, channel, &vertices).map_err(from_uv)?;
            json!({ "straightened_vertices": count })
        }
        "transform" => {
            let islands = opt_usize_list(p, "islands")?;
            let vertices = opt_u32_list(p, "vertices")?;
            let params = UvTransformParams {
                translate: opt_vec2(p, "translate")?.unwrap_or([0.0, 0.0]),
                rotate_deg: opt_f32(p, "rotate_deg")?.unwrap_or(0.0),
                scale: opt_vec2(p, "scale")?.unwrap_or([1.0, 1.0]),
                pivot: opt_vec2(p, "pivot")?,
            };
            let pivot_mode = match opt_str(p, "pivot_mode")? {
                None | Some("selection") => UvPivotMode::SelectionCenter,
                Some("island_centers") => UvPivotMode::IslandCenters,
                Some("origin") => UvPivotMode::Origin,
                Some("custom") => UvPivotMode::Custom(params.pivot.unwrap_or([0.0, 0.0])),
                Some(other) => {
                    return Err(invalid(format!(
                        "unknown pivot_mode `{other}` (selection, island_centers, origin or custom)"
                    )));
                }
            };
            let absolute = opt_bool(p, "absolute")?.unwrap_or(false);
            let count = super::transform_with_pivot(
                world,
                channel,
                islands.as_deref(),
                vertices.as_deref(),
                UvTransformOptions {
                    params,
                    pivot_mode,
                    absolute,
                    drag_id: None,
                },
            )
            .map_err(from_uv)?;
            json!({ "transformed_vertices": count })
        }
        "set_uvs" => {
            let vertices = opt_u32_list(p, "vertices")?;
            let uvs = opt_uv_list(p, "uvs")?.ok_or_else(|| invalid("set_uvs requires `uvs`"))?;
            let count = super::set_uvs(world, channel, vertices.as_deref(), &uvs).map_err(from_uv)?;
            json!({ "updated_vertices": count })
        }
        other => {
            return Err(invalid(format!(
                "unknown uv_edit op `{other}` (mark_seams, clear_seams, seams_from_islands, cut, sew, split_triangles, split_bowties, auto_unwrap, unwrap, project, projection_gizmo_drag, pack, align, distribute, straighten, transform or set_uvs)"
            )));
        }
    };

    let doc = world
        .get_resource::<ModelingDocument>()
        .ok_or_else(|| from_uv(UvError::no_document()))?;
    let active = channel.unwrap_or_else(|| {
        world
            .get_resource::<UvEditorState>()
            .map_or(0, |s| s.active_channel)
    });
    let island_count = doc
        .uv_channel(active)
        .map_or(0, |uvs| ops::find_islands(doc.mesh(), uvs).len());
    Ok(json!({
        "op": op,
        "channel": active,
        "vertices": doc.mesh().positions.len(),
        "triangles": doc.mesh().triangles.len(),
        "islands": island_count,
        "seams": doc.uv_seams().len(),
        "report": report,
    }))
}

fn save_method(world: &mut World, p: &Value) -> Result<Value, RpcError> {
    let relative = opt_str(p, "path")?.ok_or_else(|| invalid("missing required parameter `path`"))?;
    super::check_model_ron_path(relative).map_err(from_uv)?;
    let resolved = regia_agent::req_path::project_path(world, "path", relative)?;
    let root = regia_agent::req_path::project_root(world);
    regia_agent::req_path::check_derived(&root, "path", &resolved)?;
    let r = super::save_model_ron(world, relative, &resolved).map_err(from_uv)?;
    Ok(json!({
        "path": r.path,
        "format_version": r.format_version,
        "saved_channels": r.saved_channels,
        "extra_channels_omitted": r.extra_channels_omitted,
    }))
}

fn open_method(world: &mut World, p: &Value) -> Result<Value, RpcError> {
    if opt_bool(p, "convert")?.unwrap_or(false) {
        super::convert_readonly_to_model(world).map_err(from_uv)?;
        return Ok(json!({ "converted": true, "read_only": false }));
    }
    let relative = opt_str(p, "path")?
        .or(opt_str(p, "asset")?)
        .ok_or_else(|| invalid("missing required parameter `path` (or `asset` / `convert`)"))?;
    let resolved = regia_agent::req_path::project_path(world, "path", relative)?;
    let lower = relative.to_ascii_lowercase();
    let (channels, read_only) = if lower.ends_with(".model.ron") {
        (
            super::open_model_document(world, relative, &resolved).map_err(from_uv)?,
            false,
        )
    } else if lower.ends_with(".glb") || lower.ends_with(".gltf") {
        (
            super::open_readonly_mesh_asset(world, relative, &resolved).map_err(from_uv)?,
            true,
        )
    } else {
        return Err(invalid(format!(
            "`{relative}` must be a `.model.ron`, `.glb` or `.gltf` asset"
        )));
    };
    Ok(json!({
        "path": relative,
        "channel_count": channels,
        "read_only": read_only,
        "open": true,
    }))
}

fn stats_method(world: &mut World, p: &Value) -> Result<Value, RpcError> {
    let doc = world
        .get_resource::<ModelingDocument>()
        .ok_or_else(|| from_uv(UvError::no_document()))?;
    let count = doc.uv_channel_count();
    let ch = match opt_usize(p, "channel")? {
        Some(c) => c,
        None => world
            .get_resource::<UvEditorState>()
            .map_or(0, |s| s.active_channel),
    };
    let uvs = doc
        .uv_channel(ch)
        .ok_or_else(|| from_uv(UvError::invalid_channel(ch, count)))?;
    let stats = tools::compute_channel_stats(doc.mesh(), uvs);
    Ok(json!({
        "channel": ch,
        "island_count": stats.island_count,
        "overlap_area": stats.overlap_area,
        "overlapping_triangles": stats.overlapping_triangles,
        "mean_stretch": stats.mean_stretch,
        "max_stretch": stats.max_stretch,
        "tiles_used": stats.tiles_used,
        "bowtie_count": stats.bowtie_count,
        "flipped_triangles": stats.flipped_triangles,
        "mean_texel_density": stats.mean_texel_density,
    }))
}

fn preview_material_method(world: &mut World, p: &Value) -> Result<Value, RpcError> {
    let mode_s = opt_str(p, "mode")?.ok_or_else(|| invalid("missing required parameter `mode`"))?;
    if mode_s == "clear_all" {
        super::clear_all_level_previews(world);
        return Ok(json!({ "mode": "clear_all", "active_overrides": 0 }));
    }
    let entity_bits = p
        .get("entity")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid("`entity` must be an integer entity id"))?;
    let entity = crate::command::entity_from_bits(entity_bits)
        .ok_or_else(|| invalid(format!("invalid entity id `{entity_bits}`")))?;
    let channel = opt_usize(p, "channel")?.unwrap_or(0);
    if mode_s == "multi_tile" {
        let mut resolved_tiles = std::collections::BTreeMap::new();
        if let Some(tiles_val) = p.get("tiles").filter(|v| !v.is_null()) {
            let Some(obj) = tiles_val.as_object() else {
                return Err(invalid(
                    "`tiles` must be an object mapping tile ids (\"1001\", ...) to paths",
                ));
            };
            for (k, v) in obj {
                let tile_id = k
                    .parse::<u32>()
                    .map_err(|_| invalid(format!("invalid tile id key `{k}` (expected 1001..=1100)")))?;
                if regia_render::uv_tiles::tile_coords_from_id(tile_id).is_none() {
                    return Err(invalid(format!(
                        "tile id {tile_id} is out of range (1001..=1100)"
                    )));
                }
                let Some(rel) = v.as_str() else {
                    return Err(invalid(format!("tile `{k}` path must be a string")));
                };
                let disk = regia_agent::req_path::project_path(world, "tiles", rel)?;
                resolved_tiles.insert(tile_id, (rel.to_owned(), disk));
            }
        } else if let Some(pat) = opt_str(p, "pattern")? {
            let pat_path = regia_agent::req_path::project_path(world, "pattern", pat)?;
            let found =
                regia_render::uv_tiles::discover_tile_paths(&pat_path).map_err(|e| invalid(e.to_string()))?;
            let root = regia_agent::req_path::project_root(world);
            for (tile_id, disk) in found {
                let rel = disk
                    .strip_prefix(&root)
                    .unwrap_or(&disk)
                    .to_string_lossy()
                    .replace('\\', "/");
                resolved_tiles.insert(tile_id, (rel, disk));
            }
        } else {
            return Err(invalid(
                "multi_tile mode requires `tiles` object or `pattern` path",
            ));
        }
        let tile_ids =
            super::set_entity_multi_tile_preview(world, entity, &resolved_tiles, channel).map_err(from_uv)?;
        let count = world
            .get_resource::<super::LevelUvPreviews>()
            .map_or(0, super::LevelUvPreviews::len);
        return Ok(json!({
            "entity": entity_bits,
            "mode": "multi_tile",
            "channel": channel,
            "tile_count": tile_ids.len(),
            "tiles": tile_ids,
            "active_overrides": count,
        }));
    }
    let (mode, resolved_tex) = match mode_s {
        "original" => (EntityUvPreviewMode::Original, None),
        "checker" => {
            let density = opt_f32(p, "density")?.unwrap_or_else(super::default_preview_density);
            (EntityUvPreviewMode::Checker { density, channel }, None)
        }
        "texture" => {
            let tex =
                opt_str(p, "texture")?.ok_or_else(|| invalid("texture mode requires `texture` path"))?;
            let resolved = regia_agent::req_path::project_path(world, "texture", tex)?;
            (
                EntityUvPreviewMode::Texture {
                    path: tex.to_owned(),
                    channel,
                },
                Some(resolved),
            )
        }
        other => {
            return Err(invalid(format!(
                "unknown preview mode `{other}` (original, checker, texture, multi_tile or clear_all)"
            )));
        }
    };
    super::set_entity_uv_preview(world, entity, mode, resolved_tex.as_deref()).map_err(from_uv)?;
    let count = world
        .get_resource::<super::LevelUvPreviews>()
        .map_or(0, super::LevelUvPreviews::len);
    Ok(json!({
        "entity": entity_bits,
        "mode": mode_s,
        "channel": channel,
        "active_overrides": count,
    }))
}

/// UV editor agent contract and dispatcher handlers.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, crate::viewport_agent::Handler)> {
    const fn p(
        name: &'static str,
        kind: &'static str,
        required: bool,
        description: &'static str,
    ) -> ParamSchema {
        ParamSchema {
            name,
            kind,
            required,
            description,
        }
    }

    const STATUS_FIELDS: &[ParamSchema] = &[p(
        "channel",
        "integer",
        false,
        "UV channel index to inspect; default active channel",
    )];

    const VIEW_FIELDS: &[ParamSchema] = &[
        p(
            "open",
            "boolean",
            false,
            "Open or close the 2D UV view beside the 3D view",
        ),
        p(
            "active_channel",
            "integer",
            false,
            "Active UV channel index to inspect and edit",
        ),
        p(
            "checker_preview",
            "boolean",
            false,
            "Toggle UV checker preview on the 3D mesh in the level",
        ),
        p(
            "checker_tiles",
            "number",
            false,
            "Checker cells per UV unit (1..=128, default 8)",
        ),
        p("center", "array", false, "2D UV view center [u, v]"),
        p("zoom", "number", false, "2D UV view zoom (0.1..=64)"),
        p(
            "grid_subdivisions",
            "integer",
            false,
            "Grid subdivisions per UV unit (1..=64)",
        ),
        p(
            "snap_to_grid",
            "boolean",
            false,
            "Snap interactive UV transforms to the grid",
        ),
        p("show_seams", "boolean", false, "Highlight marked seam edges"),
        p("show_grid", "boolean", false, "Show UV grid lines in the 2D view"),
        p(
            "show_rulers",
            "boolean",
            false,
            "Show numbered UV rulers along canvas edges",
        ),
        p(
            "show_checker_backdrop",
            "boolean",
            false,
            "Show checker backdrop in the 2D UV view",
        ),
        p(
            "show_stretch",
            "boolean",
            false,
            "Tint triangles by UV stretch in the 2D view",
        ),
        p(
            "show_overlap",
            "boolean",
            false,
            "Highlight overlapping UV triangles in the 2D view",
        ),
        p(
            "tile_background",
            "boolean",
            false,
            "Tile background backdrop beyond tile 1001",
        ),
        p(
            "background_texture",
            "string",
            false,
            "Background texture path behind tile 1001",
        ),
        p(
            "select_mode",
            "string",
            false,
            "2D selection mode: vertex, edge, triangle, island or mesh",
        ),
        p("select_vertices", "array", false, "UV vertex indices to select"),
        p(
            "select_edges",
            "array",
            false,
            "UV edge pairs [[a, b], ...] to select",
        ),
        p(
            "select_triangles",
            "array",
            false,
            "UV triangle indices to select",
        ),
        p("select_islands", "array", false, "UV island ids to select"),
        p(
            "clear_selection",
            "boolean",
            false,
            "Clear the 2D UV selection first",
        ),
        p(
            "projection_gizmo",
            "boolean",
            false,
            "Show or hide the interactive 3D UV projection gizmo in the 3D viewport",
        ),
        p(
            "projection_mode",
            "string",
            false,
            "3D projection gizmo shape: planar, box or cylinder",
        ),
        p(
            "projection_origin",
            "array",
            false,
            "3D projection gizmo center [x, y, z] in object space",
        ),
        p(
            "projection_rotation",
            "array",
            false,
            "3D projection gizmo XYZ Euler rotation [rx, ry, rz] in degrees",
        ),
        p(
            "projection_scale",
            "array",
            false,
            "3D projection gizmo extents [sx, sy, sz] in metres",
        ),
        p(
            "projection_fit",
            "boolean",
            false,
            "Normalize UVs to [0, 1]^2 when dragging 3D projection gizmo handles",
        ),
    ];

    const CHANNEL_FIELDS: &[ParamSchema] = &[
        p("op", "string", true, "add, copy, delete or set_render"),
        p(
            "source",
            "integer",
            false,
            "copy: source UV channel index (default active)",
        ),
        p("channel", "integer", false, "delete/set_render: UV channel index"),
        p("init", "string", false, "add: zero (default), box or unwrap"),
    ];

    const EDIT_FIELDS: &[ParamSchema] = &[
        p(
            "op",
            "string",
            true,
            "mark_seams, clear_seams, seams_from_islands, cut, sew, split_triangles, split_bowties, auto_unwrap, unwrap, project, projection_gizmo_drag, pack, align, distribute, straighten, transform or set_uvs",
        ),
        p(
            "channel",
            "integer",
            false,
            "Target UV channel index (default active)",
        ),
        p(
            "edges",
            "array",
            false,
            "mark_seams/clear_seams/cut/sew: [[a, b], ...] edge pairs",
        ),
        p(
            "triangles",
            "array",
            false,
            "split_triangles/project: triangle indices",
        ),
        p("all", "boolean", false, "clear_seams: clear every seam edge"),
        p(
            "method",
            "string",
            false,
            "auto_unwrap/unwrap: fast, foil, angle or conformal",
        ),
        p(
            "angle_limit_deg",
            "number",
            false,
            "auto_unwrap: max normal deviation in degrees (1..=180, default 66)",
        ),
        p(
            "margin",
            "number",
            false,
            "auto_unwrap/pack: island gutter in UV units (0..=0.25, default 0.01)",
        ),
        p(
            "margin_px",
            "number",
            false,
            "pack: gutter in pixels at texture_size",
        ),
        p(
            "texture_size",
            "integer",
            false,
            "pack: reference texture resolution in pixels (default 1024)",
        ),
        p(
            "pack_mode",
            "string",
            false,
            "pack: repack (default), fit or stack",
        ),
        p(
            "allow_mirror",
            "boolean",
            false,
            "pack: mirror flipped islands (emits tangent warning)",
        ),
        p(
            "keep_tile",
            "boolean",
            false,
            "pack: keep each island in its current UV tile",
        ),
        p(
            "all_if_none",
            "boolean",
            false,
            "pack: pack all islands when none selected (default true)",
        ),
        p(
            "fit",
            "boolean",
            false,
            "project: fit projected UVs to [0, 1]^2 (default true)",
        ),
        p(
            "anchor",
            "string",
            false,
            "align: selection (default), tile or last_selected",
        ),
        p(
            "pivot_mode",
            "string",
            false,
            "transform: selection (default), island_centers, origin or custom",
        ),
        p(
            "absolute",
            "boolean",
            false,
            "transform: treat translate as absolute pivot destination",
        ),
        p(
            "rotate",
            "boolean",
            false,
            "pack: rotate islands to minimum-area box (default true)",
        ),
        p(
            "rescale",
            "boolean",
            false,
            "pack: equalize texel density by 3D area (default true)",
        ),
        p(
            "mode",
            "string",
            false,
            "align: left|right|center_h|bottom|top|center_v; distribute: horizontal|vertical|horizontal_centers|vertical_centers",
        ),
        p(
            "to_bounds",
            "boolean",
            false,
            "align: align against the [0, 1] UV tile instead of selection bounds",
        ),
        p(
            "islands",
            "array",
            false,
            "Island ids for pack, align, distribute or transform",
        ),
        p(
            "vertices",
            "array",
            false,
            "Vertex indices for transform or set_uvs",
        ),
        p("translate", "array", false, "transform: [du, dv] offset"),
        p(
            "rotate_deg",
            "number",
            false,
            "transform: counter-clockwise rotation in degrees",
        ),
        p("scale", "array", false, "transform: [su, sv] scale factors"),
        p(
            "pivot",
            "array",
            false,
            "transform: [u, v] pivot (default selection center)",
        ),
        p(
            "uvs",
            "array",
            false,
            "set_uvs: [[u, v], ...] coordinates matching vertices or all mesh vertices",
        ),
        p(
            "origin",
            "array",
            false,
            "project: explicit 3D projection center [x, y, z]",
        ),
        p(
            "rotation",
            "array",
            false,
            "project: explicit 3D projection XYZ Euler degrees [rx, ry, rz]",
        ),
        p(
            "projection_scale",
            "array",
            false,
            "project: explicit 3D projection extents [sx, sy, sz]",
        ),
        p(
            "handle",
            "string",
            false,
            "projection_gizmo_drag: handle id (center, move_x..z, rotate_x..z, scale_x..z)",
        ),
        p(
            "delta",
            "number",
            false,
            "projection_gizmo_drag: handle drag amount (metres or degrees)",
        ),
    ];

    const SAVE_FIELDS: &[ParamSchema] = &[p(
        "path",
        "string",
        true,
        "Project-relative path inside assets/ ending in .model.ron",
    )];

    const OPEN_FIELDS: &[ParamSchema] = &[
        p(
            "path",
            "string",
            false,
            "Project-relative `.model.ron` (editable) or `.glb`/`.gltf` (read-only) path",
        ),
        p("asset", "string", false, "Alias for `path`"),
        p(
            "convert",
            "boolean",
            false,
            "Convert an open read-only mesh into an editable model document",
        ),
    ];

    const PREVIEW_MATERIAL_FIELDS: &[ParamSchema] = &[
        p(
            "entity",
            "integer",
            false,
            "Target level entity id (omitted for `clear_all`)",
        ),
        p(
            "mode",
            "string",
            true,
            "original, checker, texture, multi_tile or clear_all",
        ),
        p(
            "density",
            "number",
            false,
            "checker: cells per UV unit (1..=128, default 8)",
        ),
        p(
            "texture",
            "string",
            false,
            "texture: project-relative texture asset path",
        ),
        p(
            "tiles",
            "object",
            false,
            "multi_tile: map of 1001-based tile ids (\"1001\", \"1002\", ...) to project-relative texture paths",
        ),
        p(
            "pattern",
            "string",
            false,
            "multi_tile: project-relative <UDIM> or 1001 tile path pattern",
        ),
        p(
            "channel",
            "integer",
            false,
            "UV channel index (0 or 1, default 0)",
        ),
    ];

    vec![
        (
            MethodSchema {
                name: "editor.preview_material",
                tool: "preview_material",
                description: "Set or clear an editor-only UV preview override (original, checker or texture) on a level mesh entity without modifying saved materials or dirtying the level.",
                params: PREVIEW_MATERIAL_FIELDS,
                result: "{ entity?, mode, channel?, active_overrides }",
                mutating: true,
                permission: Permission::EditScene,
            },
            preview_material_method,
        ),
        (
            MethodSchema {
                name: "editor.uv_open",
                tool: "uv_open",
                description: "Open a .model.ron (editable) or .glb/.gltf (read-only) asset in the UV editor panel, or convert a read-only mesh to an editable model document.",
                params: OPEN_FIELDS,
                result: "{ path?, channel_count?, read_only, open?, converted? }",
                mutating: true,
                permission: Permission::EditScene,
            },
            open_method,
        ),
        (
            MethodSchema {
                name: "editor.uv_stats",
                tool: "uv_stats",
                description: "Compute UV channel diagnostics (island count, overlap area, overlapping triangles, mean and max stretch, tiles used, bowtie count and mean texel density).",
                params: STATUS_FIELDS,
                result: "{ channel, island_count, overlap_area, overlapping_triangles, mean_stretch, max_stretch, tiles_used, bowtie_count, flipped_triangles, mean_texel_density }",
                mutating: false,
                permission: Permission::Read,
            },
            stats_method,
        ),
        (
            MethodSchema {
                name: "editor.uv_status",
                tool: "uv_status",
                description: "Inspect the open model document's UV channels, islands, marked seams, 2D view state and 3D checker preview.",
                params: STATUS_FIELDS,
                result: "{ doc, document_path, open, read_only, active_channel, channel_count, channels, seams, seam_count, checker_preview, checker_tiles, view, selection, islands, last_warning }",
                mutating: false,
                permission: Permission::Read,
            },
            status_method,
        ),
        (
            MethodSchema {
                name: "editor.uv_view",
                tool: "uv_view",
                description: "Update UV editor view state (open panel, active channel, 3D checker preview, 2D pan/zoom/grid/rulers/stretch/overlap and selection) without adding an undo entry.",
                params: VIEW_FIELDS,
                result: "{ open, active_channel, checker_preview, checker_tiles, view, selection }",
                mutating: true,
                permission: Permission::EditScene,
            },
            view_method,
        ),
        (
            MethodSchema {
                name: "editor.uv_channel",
                tool: "uv_channel",
                description: "Add, copy, delete or set-render a UV channel on the open model document as one undo step.",
                params: CHANNEL_FIELDS,
                result: "{ op, channel, channel_count, active_channel }",
                mutating: true,
                permission: Permission::EditScene,
            },
            channel_method,
        ),
        (
            MethodSchema {
                name: "editor.uv_edit",
                tool: "uv_edit",
                description: "Run one UV editor operation (seams, cut, sew, split, bowties, auto unwrap, unwrap, project, pack, align, distribute, straighten, transform or set UVs) on the open model document as one undo step.",
                params: EDIT_FIELDS,
                result: "{ op, channel, vertices, triangles, islands, seams, report }",
                mutating: true,
                permission: Permission::EditScene,
            },
            edit_method,
        ),
        (
            MethodSchema {
                name: "editor.uv_save",
                tool: "uv_save",
                description: "Save the open model document to a project-relative assets/*.model.ron file atomically (modeling-document v2, persisting all UV channels and seams).",
                params: SAVE_FIELDS,
                result: "{ path, format_version, saved_channels, extra_channels_omitted }",
                mutating: true,
                permission: Permission::Assets,
            },
            save_method,
        ),
    ]
}
