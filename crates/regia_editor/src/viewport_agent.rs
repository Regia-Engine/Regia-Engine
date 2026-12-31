// SPDX-License-Identifier: MPL-2.0
//! The viewport's agent-protocol surface (`book/agents/editor.md`): captures of any pane at any
//! quality preset, the show flags and layout, GPU picking and box select, focus, camera
//! bookmarks, possession, frame statistics, and the asset viewers.
//!
//! Coordinates are capture pixels: `x`/`y` (and box corners) are in a `width`×`height` frame
//! of the named pane (`view`), the same frame `editor.capture_viewport` returns.

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::math::{Vec2, Vec3};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::render::{PaneRequest, render_pane};
use crate::selection::{SelectMode, Selection};
use crate::viewport::{EditorCamera, ViewportSettings, ViewportStats};
use crate::views::{CameraBookmarks, ViewKind, ViewportLayout, ViewportQuality};

/// A protocol handler.
pub type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

pub(crate) const P_WIDTH: ParamSchema = ParamSchema {
    name: "width",
    kind: "number",
    required: false,
    description: "Frame width in pixels. Default 320, clamped to 64..=16384. A capture that needs more than one tile is stitched and the result includes tiles and multiple.",
};
pub(crate) const P_HEIGHT: ParamSchema = ParamSchema {
    name: "height",
    kind: "number",
    required: false,
    description: "Frame height in pixels. Default 240, clamped to 64..=16384.",
};
pub(crate) const P_PROVENANCE_CLIENT: ParamSchema = ParamSchema {
    name: "client",
    kind: "string",
    required: false,
    description: "Name of the calling client, stored in the asset's provenance.",
};
pub(crate) const P_VIEW: ParamSchema = ParamSchema {
    name: "view",
    kind: "string",
    required: false,
    description: "Pane: perspective (default, the editor camera), top, front or side.",
};
const P_QUALITY: ParamSchema = ParamSchema {
    name: "quality",
    kind: "string",
    required: false,
    description: "Preset for this call: editor, game, mobile_low, mobile_high, desktop_low, \
        desktop_high, desktop_ultra or deck. Default: the viewport's current preset.",
};

pub(crate) fn str_param<'a>(params: &'a Value, name: &str) -> Option<&'a str> {
    params.get(name).and_then(Value::as_str)
}

/// A capture side from `params[name]`, clamped to 64..=`MAX_SIDE`: an integer that does not fit in
/// `u32` (or no integer) is the default, never the largest capture.
pub(crate) fn dim(params: &Value, name: &str, default: u32) -> u32 {
    params
        .get(name)
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(default)
        .clamp(64, crate::screenshot::MAX_SIDE)
}

fn device(world: &mut World) -> Result<regia_render::RenderDevice, RpcError> {
    crate::agent_ext::viewport_device(world)
}

/// The pane request a call names (`pane`, `view`, `width`, `height`, `warm_frames`), plus the
/// quality override applied to the world's layout for the call (restored by [`with_quality`]).
pub(crate) fn pane_request(world: &World, params: &Value) -> Result<PaneRequest, RpcError> {
    let layout = world
        .get_resource::<ViewportLayout>()
        .cloned()
        .unwrap_or_default();
    let explicit_pane = match params.get("pane") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .filter(|p| *p < 4)
                .ok_or_else(|| RpcError::invalid_params("`pane` must be 0..=3"))? as usize,
        ),
    };
    let explicit_kind = match str_param(params, "view") {
        Some(name) => Some(ViewKind::from_name(name).ok_or_else(|| {
            RpcError::invalid_params(format!("unknown view `{name}` (perspective, top, front, side)"))
        })?),
        None => None,
    };
    let (pane, kind) = match (explicit_pane, explicit_kind) {
        (Some(pane), Some(kind)) => (pane, kind),
        (Some(pane), None) => (pane, layout.panes[pane].kind),
        (None, Some(kind)) => (layout.pane_index_for_kind(kind), kind),
        (None, None) => (
            layout.pane_index_for_kind(ViewKind::Perspective),
            ViewKind::Perspective,
        ),
    };
    let (_, camera) = layout.pane_camera(world, pane);
    Ok(PaneRequest {
        pane,
        kind,
        camera,
        width: dim(params, "width", 320),
        height: dim(params, "height", 240),
        ids: false,
        warm_frames: params
            .get("warm_frames")
            .and_then(Value::as_u64)
            .map_or(0, |v| v.min(16) as u32),
        // The call's view mode, else the pane's own (the View mode menu; ADR-7770).
        debug_view: call_view_mode(params)?
            .unwrap_or(layout.display(pane).view_mode)
            .debug_view(),
        reference: world
            .get_resource::<crate::reference::ViewportReferences>()
            .and_then(|r| r.panes.get(&pane).cloned()),
    })
}

/// The call's `debug_view` as a pane view mode (`None` when absent): a renderer debug view or a
/// View mode menu name (`lit_wireframe`, `wireframe_only`, `lighting_only`; ADR-7770).
fn call_view_mode(params: &Value) -> Result<Option<crate::views::ViewMode>, RpcError> {
    let Some(name) = str_param(params, "debug_view") else {
        return Ok(None);
    };
    let num = |key: &str| params.get(key).and_then(Value::as_f64).map(|v| v as f32);
    crate::views::ViewMode::from_params(name, num("tile_m"), num("target_px_per_m"), num("tolerance"))
        .map(Some)
        .ok_or_else(|| {
            RpcError::invalid_params(format!(
                "unknown debug_view `{name}` (lit, wireframe, uv_checker, texel_density, material_id, \
                 image_light, image_light_occlusion, lightmap_density, lightmap_only, lightmap_invalid, \
                 unlit, normals, base_color, roughness, metallic, ambient_occlusion, overdraw, \
                 light_complexity, shadow_cascades, lod_color, motion_vectors, mip_level, cloud_shadow_map, \
                 matcap, lit_wireframe, wireframe_only, lighting_only, scatter_lod)"
            ))
        })
}

/// Runs `f` with the call's `quality` (and `game_view`) applied to the target pane, then restores it.
fn with_quality<T>(
    world: &mut World,
    params: &Value,
    f: impl FnOnce(&mut World) -> Result<T, RpcError>,
) -> Result<T, RpcError> {
    let saved = world.get_resource_or_insert_with(ViewportLayout::default).clone();
    let pane = pane_of(world, params)?;
    let mut layout = saved.clone();
    if let Some(name) = str_param(params, "quality") {
        layout.display_mut(pane).quality = ViewportQuality::from_name(name).ok_or_else(|| {
            RpcError::invalid_params(format!(
                "unknown quality `{name}` (editor, game, mobile_low, mobile_high, desktop_low, desktop_high, desktop_ultra, deck)"
            ))
        })?;
    }
    if let Some(game_view) = params.get("game_view").and_then(Value::as_bool) {
        layout.game_view = game_view;
    }
    // A `debug_view` draws as the pane would in that view mode (one code path, ADR-7770).
    if let Some(mode) = call_view_mode(params)? {
        layout.display_mut(pane).view_mode = mode;
    }
    world.insert_resource(layout);
    let out = f(world);
    world.insert_resource(saved);
    out
}

pub(crate) fn info_json(info: &crate::render::PaneInfo) -> Value {
    let g = &info.gpu;
    json!({
        "quality": info.quality,
        "profile": info.profile,
        "taau": info.taau,
        "atmosphere": info.atmosphere,
        "possessed": info.possessed,
        "preview_sun": info.preview_sun,
        "meshes": info.meshes,
        "proxies": info.proxies,
        "local_lights": info.local_lights,
        "runtime_renderer": info.runtime_renderer,
        "debug_legend": info.debug_legend.iter().map(|e| json!({
            "name": e.name,
            "color": e.color,
            "hex": format!(
                "#{:02x}{:02x}{:02x}",
                (e.color[0] * 255.0 + 0.5) as u8,
                (e.color[1] * 255.0 + 0.5) as u8,
                (e.color[2] * 255.0 + 0.5) as u8
            ),
        })).collect::<Vec<_>>(),
        "draws": {
            "drawn": info.draws.drawn,
            "culled": info.draws.culled,
            "instanced": info.draws.instanced,
            "per_object": info.draws.per_object,
            "double_sided_per_object": info.draws.double_sided_per_object,
        },
        "gpu_ms": {
            "frame": g.frame_ms, "shadows": g.shadows_ms, "prepass": g.prepass_ms,
            "forward": g.forward_ms, "ssao": g.ssao_ms, "ssr": g.ssr_ms, "taau": g.taau_ms,
            "atmosphere": g.atmosphere_ms, "clouds": g.clouds_ms, "fog": g.fog_ms,
            "water": g.water_ms, "post": g.post_ms,
        },
        "cpu_ms": info.cpu_ms,
        // The pane display settings in effect (ADR-7770).
        "view_mode": info.view_mode,
        "render_size": info.render_size,
        "screen_percentage": info.screen_percentage,
        "exposure_ev": info.exposure_ev,
        "counters": {
            "pipelines": info.counters.pipelines,
            "bind_groups": info.counters.bind_groups,
            "blocking_polls": info.counters.blocking_polls,
            "submits": info.counters.submits,
        },
    })
}

/// The pane index a call's `view` names (as [`pane_request`] picks it).
fn pane_of(world: &World, params: &Value) -> Result<usize, RpcError> {
    pane_request(world, params).map(|request| request.pane)
}

fn reference_json(reference: &crate::reference::ReferenceImage) -> Value {
    json!({
        "mode": reference.mode.name(),
        "opacity": reference.opacity,
        "rect_uv": reference.rect_uv,
        "width": reference.texture.width(),
        "height": reference.texture.height(),
    })
}

/// `editor.set_reference`.
fn set_reference(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let pane = pane_of(world, params)?;
    let previous = world
        .get_resource::<crate::reference::ViewportReferences>()
        .and_then(|r| r.panes.get(&pane).cloned());
    let bytes = match (str_param(params, "png_base64"), str_param(params, "path")) {
        (Some(text), _) => Some(crate::reference::base64_decode(text).map_err(RpcError::invalid_params)?),
        (None, Some(path)) => Some(
            std::fs::read(crate::agent_ext::document_request_path(world, "path", path)?)
                .map_err(|err| RpcError::invalid_params(format!("cannot read `{path}`: {err}")))?,
        ),
        (None, None) => None,
    };
    let texture = match bytes {
        Some(bytes) => {
            std::sync::Arc::new(crate::reference::decode_image(&bytes).map_err(RpcError::invalid_params)?)
        }
        None => previous
            .as_ref()
            .map(|r| std::sync::Arc::clone(&r.texture))
            .ok_or_else(|| {
                RpcError::invalid_params("`png_base64` or `path` is required (the pane has no reference yet)")
            })?,
    };
    let mode = match str_param(params, "mode") {
        Some(name) => crate::reference::ReferenceMode::from_name(name).ok_or_else(|| {
            RpcError::invalid_params(format!(
                "unknown mode `{name}` (behind, over, difference, silhouette)"
            ))
        })?,
        None => previous.as_ref().map_or_else(Default::default, |r| r.mode),
    };
    let opacity = params.get("opacity").and_then(Value::as_f64).map_or_else(
        || previous.as_ref().map_or(0.5, |r| r.opacity),
        |v| (v as f32).clamp(0.0, 1.0),
    );
    let rect_uv = match params.get("rect_uv") {
        Some(value) => {
            let numbers: Vec<f32> = value
                .as_array()
                .map(|a| a.iter().filter_map(Value::as_f64).map(|v| v as f32).collect())
                .unwrap_or_default();
            let rect: [f32; 4] = numbers
                .try_into()
                .map_err(|_| RpcError::invalid_params("`rect_uv` is four numbers [u0, v0, u1, v1]"))?;
            if rect[2] <= rect[0] || rect[3] <= rect[1] {
                return Err(RpcError::invalid_params(
                    "`rect_uv` must have u1 > u0 and v1 > v0",
                ));
            }
            rect
        }
        None => previous.as_ref().map_or([0.0, 0.0, 1.0, 1.0], |r| r.rect_uv),
    };
    let reference = crate::reference::ReferenceImage {
        texture,
        opacity,
        mode,
        rect_uv,
    };
    let out = reference_json(&reference);
    world
        .get_resource_or_insert_with(crate::reference::ViewportReferences::default)
        .panes
        .insert(pane, reference);
    Ok(out)
}

/// `editor.clear_reference`.
fn clear_reference(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let pane = if params.get("view").is_some() {
        Some(pane_of(world, params)?)
    } else {
        None
    };
    let mut references = world.get_resource_or_insert_with(crate::reference::ViewportReferences::default);
    let cleared = match pane {
        Some(pane) => references.panes.remove(&pane).is_some(),
        None => {
            let any = !references.panes.is_empty();
            references.panes.clear();
            any
        }
    };
    Ok(json!({ "cleared": cleared }))
}

/// Decodes an encoded image (PNG, JPEG, WebP, BMP, TGA) into a validated straight-RGBA8 sRGB
/// [`regia_render::MatcapImage`].
pub(crate) fn decode_matcap_bytes(bytes: &[u8]) -> Result<regia_render::MatcapImage, String> {
    let decoded =
        image::load_from_memory(bytes).map_err(|err| format!("cannot decode matcap image: {err}"))?;
    let rgba = decoded.to_rgba8();
    let (width, height) = rgba.dimensions();
    regia_render::MatcapImage::new(width, height, rgba.into_raw()).map_err(|err| err.to_string())
}

fn matcap_state_json(
    pane: usize,
    view_mode: crate::views::ViewMode,
    source: &regia_render::MatcapSource,
) -> Value {
    let img = source.image();
    json!({
        "pane": pane,
        "view_mode": view_mode.name(),
        "matcap": {
            "kind": source.kind_name(),
            "preset": source.preset().map(regia_render::MatcapPreset::name),
            "label": source.label(),
            "width": img.width,
            "height": img.height,
        },
        "presets": regia_render::MatcapPreset::NAMES,
    })
}

/// `editor.set_matcap` (ADR-15975): selects matcap viewport mode and/or active matcap image.
fn set_matcap(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let pane = pane_of(world, params)?;
    let preset_name = str_param(params, "preset");
    let path_str = str_param(params, "path");
    let b64_str = str_param(params, "png_base64");
    let source_count =
        usize::from(preset_name.is_some()) + usize::from(path_str.is_some()) + usize::from(b64_str.is_some());
    if source_count > 1 {
        return Err(RpcError::invalid_params(
            "pass at most one of `preset`, `path` or `png_base64`",
        ));
    }
    let explicit_enabled = match params.get("enabled") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(on)) => Some(*on),
        Some(_) => return Err(RpcError::invalid_params("`enabled` must be a bool")),
    };
    let explicit_view_mode = match params.get("view_mode") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let name = value
                .as_str()
                .ok_or_else(|| RpcError::invalid_params("`view_mode` must be a string"))?;
            Some(
                crate::views::ViewMode::from_name(name)
                    .ok_or_else(|| RpcError::invalid_params(format!("unknown view_mode `{name}`")))?,
            )
        }
    };

    // Parse and validate the new matcap source before mutating any world resource.
    let new_source = if let Some(name) = preset_name {
        let preset = regia_render::MatcapPreset::from_name(name).ok_or_else(|| {
            RpcError::invalid_params(format!(
                "unknown matcap preset `{name}` ({})",
                regia_render::MatcapPreset::NAMES.join(", ")
            ))
        })?;
        Some(regia_render::MatcapSource::Builtin(preset))
    } else if let Some(text) = b64_str {
        let bytes = crate::reference::base64_decode(text).map_err(RpcError::invalid_params)?;
        let image = decode_matcap_bytes(&bytes).map_err(RpcError::invalid_params)?;
        let label = str_param(params, "label").unwrap_or("custom").to_owned();
        Some(regia_render::MatcapSource::custom(
            label,
            std::sync::Arc::new(image),
        ))
    } else if let Some(path) = path_str {
        let resolved = crate::agent_ext::document_request_path(world, "path", path)?;
        let bytes = std::fs::read(&resolved)
            .map_err(|err| RpcError::invalid_params(format!("cannot read `{path}`: {err}")))?;
        let image = decode_matcap_bytes(&bytes).map_err(RpcError::invalid_params)?;
        let label = str_param(params, "label")
            .map(str::to_owned)
            .or_else(|| resolved.file_name().and_then(|n| n.to_str()).map(str::to_owned))
            .unwrap_or_else(|| "custom".to_owned());
        Some(regia_render::MatcapSource::custom(
            label,
            std::sync::Arc::new(image),
        ))
    } else {
        None
    };

    if let Some(source) = new_source {
        if let Some(preset) = source.preset()
            && let Some(mut prefs) = world.get_resource_mut::<crate::editor_prefs::EditorPreferences>()
        {
            let _ = prefs.set(
                "viewport.matcap",
                &crate::editor_prefs::PrefValue::Text(preset.name().to_owned()),
            );
        }
        world
            .get_resource_or_insert_with(regia_render::MatcapSettings::default)
            .source = source;
    }

    let mut layout = world.get_resource_or_insert_with(ViewportLayout::default).clone();
    if let Some(mode) = explicit_view_mode {
        layout.display_mut(pane).view_mode = mode;
    } else if let Some(enabled) = explicit_enabled {
        layout.display_mut(pane).view_mode = if enabled {
            crate::views::ViewMode::Matcap
        } else {
            crate::views::ViewMode::Lit
        };
    } else if source_count > 0 {
        layout.display_mut(pane).view_mode = crate::views::ViewMode::Matcap;
    }
    let view_mode = layout.display(pane).view_mode;
    world.insert_resource(layout);
    let source = world
        .get_resource::<regia_render::MatcapSettings>()
        .map(|m| m.source.clone())
        .unwrap_or_default();
    Ok(matcap_state_json(pane, view_mode, &source))
}

/// `editor.get_matcap` (ADR-15975): returns the pane's view mode and active session matcap.
fn get_matcap(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let pane = pane_of(world, params)?;
    let view_mode = world
        .get_resource::<ViewportLayout>()
        .map_or(crate::views::ViewMode::Lit, |layout| {
            layout.display(pane).view_mode
        });
    let source = world
        .get_resource::<regia_render::MatcapSettings>()
        .map(|m| m.source.clone())
        .unwrap_or_default();
    Ok(matcap_state_json(pane, view_mode, &source))
}

/// `editor.get_reference`.
fn get_reference(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let pane = pane_of(world, params)?;
    Ok(world
        .get_resource::<crate::reference::ViewportReferences>()
        .and_then(|r| r.panes.get(&pane))
        .map_or_else(
            || json!({ "reference": null }),
            |r| json!({ "reference": reference_json(r) }),
        ))
}

/// `editor.capture_viewport`.
fn capture_viewport(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    // `client`: that play-in-editor client's view, its own camera and renderer (ADR-2623).
    if crate::pie_worlds::client_param(params)?.is_some() {
        return crate::pie_worlds::capture_client(world, params);
    }
    let device = device(world)?;
    with_quality(world, params, |world| {
        let request = pane_request(world, params)?;
        let (image, tiles, info) = crate::screenshot::render_pane_tiles(&device, world, &request, true)
            .map_err(|err| {
                if matches!(err, crate::screenshot::ShotError::RenderFailed) {
                    RpcError::new(
                        regia_agent::protocol::UNSUPPORTED,
                        "F0011",
                        "the viewport capture produced no image",
                        "a Vulkan adapter (lavapipe or hardware) is required",
                    )
                } else {
                    err.to_rpc()
                }
            })?;
        let png = crate::render::viewport_png_base64(&image).map_err(RpcError::internal)?;
        let report = crate::viewport::measure_viewport_with(&image, &crate::theme::tokens(world).overlay);
        Ok(json!({
            "width": image.width(),
            "height": image.height(),
            "mime": "image/png",
            "png_base64": png,
            "tiles": tiles,
            "multiple": tiles > 1,
            "view": request.kind.name(),
            "sky_luminance": report.sky_luminance,
            "sky_blue_bias": report.sky_blue_bias,
            "lit_peak": report.lit_peak,
            "shading_range": report.shading_range,
            "selection_highlight": report.selection_highlight,
            "grid_pixels": report.grid_pixels,
            "gizmo_axes": report.gizmo_axes,
            "taau": info.taau,
            "profile": info.profile,
            "quality": info.quality,
            "info": info_json(&info),
            "reference": request.reference.as_ref().map(reference_json),
        }))
    })
}

// Editor agent requests run in the edit world; the visible viewport may be in PIE.
#[derive(Resource, Default)]
struct PendingDebugFlags {
    pane: usize,
    fog: Option<bool>,
    colliders: Option<bool>,
    colliders_selected: Option<bool>,
    navigation: Option<bool>,
    paths: Option<bool>,
    game_view: Option<bool>,
    lockstep: Option<bool>,
}

/// Applies queued agent debug flags to play once, preserving subsequent play-view GUI edits.
pub(crate) fn sync_debug_flags(edit: &mut World, mut play: Option<&mut World>) {
    // The fog debug view fills the game's `FogDebugView` only while a world's Show ▸ Fog is on.
    for world in [Some(&mut *edit), play.as_deref_mut()].into_iter().flatten() {
        let on = world.get_resource::<ViewportLayout>().is_some_and(|layout| {
            layout
                .visible_pane_indices()
                .into_iter()
                .any(|pane| layout.effective_show_for(pane).fog)
        });
        crate::fog_debug::sync_flag(world, on);
    }
    let pending = edit.remove_resource::<PendingDebugFlags>();
    if let (Some(pending), Some(play)) = (pending, play) {
        let mut layout = play.get_resource_or_insert_with(ViewportLayout::default);
        let show = &mut layout.display_mut(pending.pane).show;
        for (value, slot) in [
            (pending.colliders, &mut show.colliders),
            (pending.colliders_selected, &mut show.colliders_selected),
            (pending.navigation, &mut show.navigation),
            (pending.paths, &mut show.paths),
            (pending.fog, &mut show.fog),
            (pending.lockstep, &mut show.lockstep),
        ] {
            if let Some(value) = value {
                *slot = value;
            }
        }
        if let Some(value) = pending.game_view {
            layout.game_view = value;
        }
    }
}

/// `editor.set_viewport`.
pub(crate) fn set_viewport(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    // `layout: "2d" | "3d"` switches between the 2D scene view and the 3D pane layout
    // (spec 86 § 17.1); the other layout names arrange the 3D panes.
    let view_switch = match str_param(params, "layout") {
        Some("2d") => Some(true),
        Some("3d") => Some(false),
        _ => None,
    };
    let mut settings = world
        .get_resource_or_insert_with(ViewportSettings::default)
        .clone();
    let mut layout = world.get_resource_or_insert_with(ViewportLayout::default).clone();
    let flag = |name: &str| params.get(name).and_then(Value::as_bool);
    if let Some(value) = params.get("overlay_blur") {
        let radius = value.as_f64().filter(|r| r.is_finite()).ok_or_else(|| {
            RpcError::invalid_params("`overlay_blur` must be a number of points, 0 for off")
        })?;
        if !(0.0..=f64::from(crate::viewport_blur::MAX_OVERLAY_BLUR)).contains(&radius) {
            return Err(RpcError::invalid_params(format!(
                "overlay_blur {radius} is outside 0..=64"
            )));
        }
        settings.overlay_blur = radius as f32;
    }
    if let Some(labels) = flag("labels") {
        settings.labels = labels;
    }
    if let Some(realtime) = flag("realtime") {
        settings.realtime = realtime;
    }
    if let Some(value) = flag("game_view") {
        layout.game_view = value;
    }
    if let Some(value) = flag("possessed") {
        layout.possessed = value;
    }
    if let Some(name) = str_param(params, "layout")
        && view_switch.is_none()
        && !layout.set_layout_name(name)
    {
        return Err(RpcError::invalid_params(format!(
            "unknown layout `{name}` (single, quad, side_by_side, stacked, one_large_two, 2d, 3d)"
        )));
    }
    // Target pane for per-pane display, quality, show flags and (when explicit) camera parameters
    // (ADR-7770, ADR-14089). Camera navigation fields default to the perspective pane when `pane`
    // is omitted so existing callers stay unaffected by hover or restored active-pane focus.
    let explicit_pane = match params.get("pane") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .filter(|p| *p < 4)
                .ok_or_else(|| RpcError::invalid_params("`pane` must be 0..=3"))? as usize,
        ),
    };
    let pane = explicit_pane.unwrap_or_else(|| layout.active_pane());
    let nav_pane = explicit_pane.unwrap_or_else(|| layout.pane_index_for_kind(ViewKind::Perspective));
    if let Some(name) = str_param(params, "quality") {
        layout.display_mut(pane).quality = ViewportQuality::from_name(name)
            .ok_or_else(|| RpcError::invalid_params(format!("unknown quality `{name}`")))?;
    }
    for name in crate::views::ShowFlags::NAMES {
        if let Some(value) = flag(name)
            && let Some(slot) = layout.display_mut(pane).show.flag_mut(name)
        {
            *slot = value;
        }
    }
    // Keep the viewport-wide grid and audio switches in sync: enabling on any pane turns the
    // master switch on, and disabling turns it off once no visible pane still requests it.
    if let Some(grid) = flag("grid")
        && (grid || !layout.any_visible_pane_show(|s| s.grid))
    {
        settings.grid = grid;
    }
    if let Some(audio) = flag("audio")
        && (audio || !layout.any_visible_pane_show(|s| s.audio))
    {
        settings.audio = audio;
    }
    // Composition guides (ADR-7768): `guides { thirds, center, safe_areas, letterbox }`.
    if let Some(guides) = params.get("guides") {
        crate::overlays::apply_guides_param(world, guides)?;
    }
    // Camera navigation (ADR-7755, ADR-14089): applied only when every field is valid.
    crate::camera_nav_agent::apply_nav_params_for_pane(world, &mut layout, nav_pane, params)?;
    crate::viewport_badges::apply_display_params(&mut layout, pane, params)?;
    let display = *layout.display(pane);
    let show = display.show;
    let mut out = json!({
        "grid": show.grid && settings.grid,
        "origin": show.origin,
        "labels": settings.labels,
        "realtime": settings.realtime,
        "overlay_blur": settings.overlay_blur,
        "quality": display.quality.name(),
        "layout": layout.layout_name(),
        "icons": show.icons,
        "bounds": show.bounds,
        "outline": show.outline,
        "proxies": show.proxies,
        "stats": show.stats,
        "info": show.info,
        "preview_light": show.preview_light,
        "colliders": show.colliders,
        "colliders_selected": show.colliders_selected,
        "light_radii": show.light_radii,
        "navigation": show.navigation,
        "paths": show.paths,
        "lockstep": show.lockstep,
        "post_volumes": show.post_volumes,
        "fog": show.fog,
        "ai_bt": show.ai_bt,
        "ai_state_tree": show.ai_state_tree,
        "ai_goap": show.ai_goap,
        "ai_squad": show.ai_squad,
        "ai_formation": show.ai_formation,
        "ai_move_to": show.ai_move_to,
        "ai_blackboard": show.ai_blackboard,
        "mesh_normals": show.mesh_normals,
        "mesh_tangents": show.mesh_tangents,
        "mesh_vertices": show.mesh_vertices,
        "mesh_pivots": show.mesh_pivots,
        "audio": show.audio && settings.audio,
        "game_view": layout.game_view,
        "possessed": layout.possessed,
        "guides": crate::overlays::guides_json(world),
        "pane": pane,
        "view_mode": display.view_mode.name(),
        "icon_filters": crate::viewport_badges::icon_filters_json(&display.icons),
        "icon_states": crate::viewport_badges::icon_states_json(&display.icons),
        "icon_size": display.icons.size_percent,
        "icon_opacity": display.icons.opacity_percent,
        "exposure": display.exposure.name(),
        "exposure_ev": display.exposure.fixed_ev(),
        "screen_percentage": display.screen_percentage(),
        "level_audio": display.level_audio,
        "level_doppler": display.level_doppler,
        "gizmo_hidden": display.gizmo_hidden,
        "lod": display.lod.name(),
    });
    if let Value::Object(fields) = &mut out {
        fields.extend(crate::camera_nav_agent::nav_json_for_pane(
            world, &layout, nav_pane,
        ));
    }
    let ai_touched = [
        "ai_bt",
        "ai_state_tree",
        "ai_goap",
        "ai_squad",
        "ai_formation",
        "ai_move_to",
        "ai_blackboard",
    ]
    .iter()
    .any(|name| flag(name).is_some());
    world.insert_resource(settings);
    world.insert_resource(regia_terrain::ScatterLodDebug {
        enabled: layout.display(pane).view_mode == crate::views::ViewMode::ScatterLod,
    });
    world.insert_resource(layout);
    if let Some(two_d) = view_switch {
        crate::mode2d::scene_view::set_layout(world, two_d);
        if let Some(layout) = world.get_resource::<ViewportLayout>() {
            out["layout"] = json!(layout.layout_name());
        }
    }
    out["view"] = json!(if crate::mode2d::scene_view::is_active(world) {
        "2d"
    } else {
        "3d"
    });
    if ai_touched {
        // `None` forces the layer write. A failed call returned before this insert.
        crate::viewport::sync_ai_debug_from_show(world, &show, None);
    }
    if [
        "colliders",
        "colliders_selected",
        "navigation",
        "paths",
        "fog",
        "lockstep",
        "game_view",
    ]
    .iter()
    .any(|name| flag(name).is_some())
    {
        let mut pending = world.get_resource_or_insert_with(PendingDebugFlags::default);
        pending.pane = pane;
        if let Some(value) = flag("colliders") {
            pending.colliders = Some(value);
        }
        if let Some(value) = flag("colliders_selected") {
            pending.colliders_selected = Some(value);
        }
        if let Some(value) = flag("navigation") {
            pending.navigation = Some(value);
        }
        if let Some(value) = flag("paths") {
            pending.paths = Some(value);
        }
        if let Some(value) = flag("fog") {
            pending.fog = Some(value);
        }
        if let Some(value) = flag("lockstep") {
            pending.lockstep = Some(value);
        }
        if let Some(value) = flag("game_view") {
            pending.game_view = Some(value);
        }
    }
    Ok(out)
}

pub(crate) fn entity_json(world: &World, entity: Entity) -> Value {
    json!({ "entity": entity.to_bits(), "name": crate::outliner::display_name(world, entity) })
}

/// Renders the named pane's id buffer.
pub(crate) fn id_frame(world: &mut World, params: &Value) -> Result<crate::render::PaneFrame, RpcError> {
    let device = device(world)?;
    let mut request = pane_request(world, params)?;
    request.ids = true;
    render_pane(&device, world, &request)
        .filter(|frame| frame.ids.is_some())
        .ok_or_else(|| RpcError::internal("the id buffer could not be rendered"))
}

/// `editor.pick`.
fn pick(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if crate::mode2d::scene_view::is_active(world) {
        return crate::mode2d::scene_view::pick_click(world, params);
    }
    let x = params
        .get("x")
        .and_then(Value::as_f64)
        .ok_or_else(|| RpcError::invalid_params("`x` is required"))?;
    let y = params
        .get("y")
        .and_then(Value::as_f64)
        .ok_or_else(|| RpcError::invalid_params("`y` is required"))?;
    let pixel = Vec2::new(x as f32, y as f32);
    // Without an adapter (a headless editor, ADR-2412) or on request, the CPU fallback (ADR-7204).
    let cpu_req = match params.get("cpu") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(RpcError::invalid_params("`cpu` must be a boolean")),
    };
    let cpu = cpu_req || device(world).is_err();
    let hit = if cpu {
        let request = pane_request(world, params)?;
        let view = crate::ortho_panes::pane_view(world, request.kind, &request.camera);
        let (origin, direction) = view.ray(pixel, Vec2::new(request.width as f32, request.height as f32));
        crate::viewport_ops::cpu_pick(world, origin, direction, view.far)
    } else {
        let frame = id_frame(world, params)?;
        crate::viewport::pick_in_frame(world, &frame, pixel)
    };
    // A locked entity (the Outliner lock) is never picked.
    let hit = hit.filter(|(entity, _)| !crate::viewport_ops::is_locked(world, *entity));
    let method = if cpu { "cpu" } else { "gpu" };
    let select = params.get("select").and_then(Value::as_bool).unwrap_or(false);
    Ok(match hit {
        Some((entity, position)) => {
            if select {
                let mut selection = world.get_resource_or_insert_with(Selection::default).clone();
                selection.select(entity, SelectMode::Replace);
                world.insert_resource(selection);
            }
            let mut out = entity_json(world, entity);
            out["position"] = json!(position.to_array());
            out["terrain"] = json!(world.get::<regia_terrain::Terrain>(entity).is_some());
            out["method"] = json!(method);
            out
        }
        None => json!({ "entity": null, "method": method }),
    })
}

/// `editor.pick_hit`: the mesh surface under a capture pixel.
fn pick_hit(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let coord = |name: &str| {
        params
            .get(name)
            .and_then(Value::as_f64)
            .ok_or_else(|| RpcError::invalid_params(format!("`{name}` is required")))
    };
    let (x, y) = (coord("x")?, coord("y")?);
    let cull = match str_param(params, "cull") {
        None => crate::picking::FaceCull::None,
        Some(name) => crate::picking::FaceCull::from_name(name)
            .ok_or_else(|| RpcError::invalid_params(format!("unknown cull `{name}` (none, back)")))?,
    };
    let frame = id_frame(world, params)?;
    let hit = crate::viewport::pick_hit_in_frame(world, &frame, Vec2::new(x as f32, y as f32), cull);
    Ok(match hit {
        Some(hit) => {
            let mut out = entity_json(world, hit.entity);
            out["owner"] = json!(hit.owner.to_bits());
            out["owner_name"] = json!(crate::outliner::display_name(world, hit.owner));
            out["position"] = json!(hit.position.to_array());
            out["normal"] = json!(hit.normal.to_array());
            out["smooth_normal"] = json!(hit.smooth_normal.to_array());
            out["triangle"] = json!(hit.triangle);
            out["indices"] = json!(hit.indices);
            out["barycentric"] = json!(hit.barycentric.to_array());
            out["distance"] = json!(hit.distance);
            out["front_face"] = json!(hit.front_face);
            out
        }
        None => json!({ "entity": null }),
    })
}

/// An optional array of `N` numbers.
fn floats<const N: usize>(params: &Value, name: &str) -> Result<Option<[f32; N]>, RpcError> {
    let Some(value) = params.get(name).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let bad = || RpcError::invalid_params(format!("`{name}` must be an array of {N} numbers"));
    let items = value.as_array().filter(|a| a.len() == N).ok_or_else(bad)?;
    let mut out = [0.0; N];
    for (slot, item) in out.iter_mut().zip(items) {
        *slot = item.as_f64().ok_or_else(bad)? as f32;
        // `1e39` casts to infinity: refuse it rather than store a non-finite override.
        if !slot.is_finite() {
            return Err(bad());
        }
    }
    Ok(Some(out))
}

fn override_json(value: Option<&regia_render::RenderOverride>) -> Value {
    match value {
        Some(o) => json!({
            "tint": o.tint,
            "emissive": o.emissive,
            "alpha": o.alpha,
            "xray": o.xray,
            "unlit": o.unlit,
            "blends": o.blends(),
            "sort_bias": o.sort_bias,
        }),
        None => Value::Null,
    }
}

/// `editor.set_render_override`: per-entity tint, glow, ghost, x-ray and unlit overrides.
fn set_render_override(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let bits = params
        .get("entity")
        .and_then(Value::as_u64)
        .ok_or_else(|| RpcError::invalid_params("`entity` (entity bits) is required"))?;
    let entity = crate::command::entity_from_bits(bits)
        .filter(|e| world.get_entity(*e).is_ok())
        .ok_or_else(|| RpcError::invalid_params(format!("no entity {bits}")))?;
    if params.get("clear").and_then(Value::as_bool).unwrap_or(false) {
        world.entity_mut(entity).remove::<regia_render::RenderOverride>();
    } else {
        let alpha = params.get("alpha").and_then(Value::as_f64).map(|v| v as f32);
        if alpha.is_some_and(|a| !a.is_finite()) {
            return Err(RpcError::invalid_params("`alpha` must be a finite number"));
        }
        let sort_bias = match params.get("sort_bias") {
            None => 0,
            Some(value) => value
                .as_i64()
                .and_then(|v| i32::try_from(v).ok())
                .ok_or_else(|| RpcError::invalid_params("`sort_bias` must be a signed 32-bit integer"))?,
        };
        let value = regia_render::RenderOverride {
            sort_bias,
            tint: floats::<4>(params, "tint")?,
            emissive: floats::<3>(params, "emissive")?,
            alpha,
            xray: params.get("xray").and_then(Value::as_bool).unwrap_or(false),
            unlit: params.get("unlit").and_then(Value::as_bool).unwrap_or(false),
        };
        world.entity_mut(entity).insert(value);
    }
    let mut out = entity_json(world, entity);
    out["override"] = override_json(world.get::<regia_render::RenderOverride>(entity));
    out["undoable"] = json!(false);
    Ok(out)
}

/// The `select_mode` param of the box and lasso select (ADR-13223).
const P_SELECT_MODE: ParamSchema = ParamSchema {
    name: "select_mode",
    kind: "string",
    required: false,
    description: "touching, enclosed or direction (left to right encloses); default: the \
        viewport.box_select_mode preference.",
};
/// The `occluded` param of the box and lasso select.
const P_OCCLUDED: ParamSchema = ParamSchema {
    name: "occluded",
    kind: "boolean",
    required: false,
    description: "Also select objects hidden behind others (by their projected bounds); default: the \
        viewport.box_select_occluded preference. Always on for the CPU fallback.",
};
/// The `cpu` param of the box and lasso select.
const P_REGION_CPU: ParamSchema = ParamSchema {
    name: "cpu",
    kind: "boolean",
    required: false,
    description: "Select by projected bounds without rendering (used anyway without an adapter).",
};
/// The result of the box and lasso select.
const REGION_RESULT: &str = "{ entities: [{entity, name}], mode, selection: [entity bits], method: cpu|gpu, \
    select_mode, enclose, occluded }";

/// `editor.box_select`.
fn box_select(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let coord = |name: &str| {
        params
            .get(name)
            .and_then(Value::as_f64)
            .map(|v| v.max(0.0) as f32)
            .ok_or_else(|| RpcError::invalid_params(format!("`{name}` is required")))
    };
    let (x0, y0, x1, y1) = (coord("x0")?, coord("y0")?, coord("x1")?, coord("y1")?);
    region_call(
        world,
        params,
        &crate::region_select::RegionShape::Rect([x0, y0], [x1, y1]),
    )
}

/// Runs a box or lasso select call: the `mode`, `select_mode`, `occluded` and `cpu` params, the
/// id buffer (or, with `cpu` or without an adapter, the entities' projected bounds), locked
/// entities left out (ADR-13223).
fn region_call(
    world: &mut World,
    params: &Value,
    shape: &crate::region_select::RegionShape,
) -> Result<Value, RpcError> {
    let mode = region_mode(params)?;
    let (select_mode, occluded) = crate::region_select::rule_overrides(params)?;
    let request = pane_request(world, params)?;
    let size = [request.width, request.height];
    let cpu_req = match params.get("cpu") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(RpcError::invalid_params("`cpu` must be a boolean")),
    };
    let cpu = cpu_req || device(world).is_err();
    let (found, rule) = if cpu {
        // No id buffer: no pixel is known to be visible, so the bounds stand in for every object.
        let view = crate::ortho_panes::pane_view(world, request.kind, &request.camera);
        crate::region_select::select_in_shape(world, None, &view, size, shape, (select_mode, Some(true)))
    } else {
        let frame = id_frame(world, params)?;
        crate::region_select::select_in_shape(
            world,
            frame.ids.as_ref(),
            &frame.view,
            size,
            shape,
            (select_mode, occluded),
        )
    };
    let mut selection = world.get_resource_or_insert_with(Selection::default).clone();
    selection.apply_region(&found, mode);
    world.insert_resource(selection);
    let entities: Vec<Value> = found.iter().map(|e| entity_json(world, *e)).collect();
    let selected: Vec<u64> = world
        .resource::<Selection>()
        .entities()
        .iter()
        .map(|e| e.to_bits())
        .collect();
    let select_mode = select_mode.unwrap_or(crate::region_select::rule_prefs(world).0);
    Ok(json!({
        "entities": entities,
        "mode": mode.name(),
        "selection": selected,
        "method": if cpu { "cpu" } else { "gpu" },
        "select_mode": select_mode.name(),
        "enclose": rule.enclose,
        "occluded": rule.occluded,
    }))
}

/// The `mode` of `editor.box_select` and `editor.lasso_select` (ADR-7769).
fn region_mode(params: &Value) -> Result<crate::selection::RegionMode, RpcError> {
    let name = str_param(params, "mode").unwrap_or("set");
    crate::selection::RegionMode::parse(name).ok_or_else(|| {
        RpcError::invalid_params(format!("unknown mode `{name}` (set, add, subtract, toggle)"))
    })
}

/// `editor.lasso_select` (P-064, ADR-7769): the entities with an id-buffer pixel inside a
/// freehand polygon, applied like a box select.
fn lasso_select(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let points = params
        .get("points")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::invalid_params("`points` ([[x, y], ...], pixels) is required"))?;
    let polygon: Vec<[f32; 2]> = points
        .iter()
        .map(|p| {
            let xy = p.as_array().filter(|a| a.len() == 2)?;
            let x = xy[0].as_f64()? as f32;
            let y = xy[1].as_f64()? as f32;
            (x.is_finite() && y.is_finite()).then_some([x, y])
        })
        .collect::<Option<_>>()
        .ok_or_else(|| RpcError::invalid_params("every point is a finite [x, y] pair"))?;
    if polygon.len() < 3 {
        return Err(RpcError::invalid_params("a lasso needs at least 3 points"));
    }
    region_call(world, params, &crate::region_select::RegionShape::Lasso(polygon))
}

fn camera_json(camera: &EditorCamera) -> Value {
    json!({
        "target": camera.target.to_array(),
        "distance": camera.distance,
        "yaw": camera.yaw,
        "pitch": camera.pitch,
        "eye": camera.eye().to_array(),
    })
}

/// `editor.focus`.
fn focus(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entities: Vec<Entity> = match params.get("entities").and_then(Value::as_array) {
        Some(list) => list
            .iter()
            .filter_map(Value::as_u64)
            .filter_map(crate::command::entity_from_bits)
            .filter(|e| world.get_entity(*e).is_ok())
            .collect(),
        None => world
            .get_resource::<Selection>()
            .map(|s| s.entities().to_vec())
            .unwrap_or_default(),
    };
    if entities.is_empty() {
        return Err(RpcError::invalid_params(
            "nothing to focus: pass `entities` or select something",
        ));
    }
    let mut camera = world.get_resource_or_insert_with(EditorCamera::default).clone();
    crate::viewport::focus_camera(world, &mut camera, &entities);
    world.insert_resource(camera.clone());
    Ok(camera_json(&camera))
}

/// `editor.bookmark`.
fn bookmark(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut marks = world
        .get_resource_or_insert_with(CameraBookmarks::default)
        .clone();
    let action = str_param(params, "action").unwrap_or("list");
    let slot = params.get("slot").and_then(Value::as_u64).map(|s| s as usize);
    let out = match action {
        "set" => {
            let slot = slot.ok_or_else(|| RpcError::invalid_params("`slot` (0-9) is required"))?;
            let camera = world.get_resource_or_insert_with(EditorCamera::default).clone();
            if !marks.set(slot, camera.clone()) {
                return Err(RpcError::invalid_params("`slot` must be 0-9"));
            }
            json!({ "slot": slot, "camera": camera_json(&camera) })
        }
        "recall" => {
            let slot = slot.ok_or_else(|| RpcError::invalid_params("`slot` (0-9) is required"))?;
            let camera = marks.get(slot).cloned().ok_or_else(|| {
                RpcError::not_found(
                    format!("bookmark {slot} is empty"),
                    "store one with action \"set\"",
                )
            })?;
            world.insert_resource(camera.clone());
            json!({ "slot": slot, "camera": camera_json(&camera) })
        }
        "list" => {
            let slots: Vec<Value> = (0..10)
                .filter_map(|i| {
                    marks
                        .get(i)
                        .map(|c| json!({ "slot": i, "camera": camera_json(c) }))
                })
                .collect();
            json!({ "bookmarks": slots })
        }
        other => {
            return Err(RpcError::invalid_params(format!(
                "unknown action `{other}` (set, recall, list)"
            )));
        }
    };
    world.insert_resource(marks);
    Ok(out)
}

/// `editor.viewport_stats`.
fn viewport_stats(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let stats = world.get_resource_or_insert_with(ViewportStats::default).clone();
    Ok(json!({
        "fps": stats.fps(),
        "median_frame_ms": stats.median().unwrap_or(0.0) * 1000.0,
        "hitches": stats.hitches,
        "frames": stats.frames,
        "last": stats.last.as_ref().map(info_json),
        "lines": stats.lines(),
        "pane": pane_json(world, &stats),
        "overlay_blur": world.get_resource::<crate::viewport_blur::ViewportBlurState>().map_or(
            json!({ "chips": 0, "shaded_pixels": 0 }),
            |state| json!({ "chips": state.chips, "shaded_pixels": state.shaded_pixels }),
        ),
    }))
}

/// The `pane` object of `editor.viewport_stats`: the path the panel's pictures take to egui and
/// the pane texture counters.
fn pane_json(world: &World, stats: &ViewportStats) -> Value {
    let textures = world
        .get_resource::<crate::pane_texture::PaneTextures>()
        .map(crate::pane_texture::PaneTextures::stats);
    json!({
        // The setting (`gpu` / `cpu`); `none` when the shell installed no pane textures
        // (headless runs always read back).
        "setting": textures.map_or("none", |t| t.path.name()),
        // What the last picture actually used.
        "path": stats.pane_path.map(crate::pane_texture::PanePath::name),
        "pictures_per_second": stats.pane_fps(),
        "pictures": stats.pane_frames,
        "textures": textures.map(|t| json!({
            "live": t.live,
            "registered": t.registered,
            "freed": t.freed,
            "rebound": t.rebound,
            "last_size": t.last_size,
        })),
        // The kept egui textures of the pane pictures and grid/outline stamps (ADR-10809):
        // `unchanged` stamps were shown without an upload.
        "stamps": world.get_resource::<crate::pane_stamps::PaneStamps>().map(|s| json!({
            "live": s.live(),
            "created": s.created(),
            "uploads": s.uploads(),
            "unchanged": s.unchanged(),
        })),
    })
}

/// `editor.viewport_pane_path`.
fn viewport_pane_path(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let Some(textures) = world.get_resource::<crate::pane_texture::PaneTextures>().cloned() else {
        return Err(RpcError::not_found(
            "pane_textures_unavailable",
            "only the windowed editor shows panes from GPU textures; headless captures always read back",
        ));
    };
    if let Some(text) = str_param(params, "path") {
        let path = crate::pane_texture::PanePath::parse(text)
            .ok_or_else(|| RpcError::invalid_params(format!("unknown path `{text}` (gpu, cpu)")))?;
        textures.set_path(path);
    }
    let stats = textures.stats();
    Ok(json!({ "path": stats.path.name(), "live": stats.live }))
}

/// `editor.view_asset`.
fn view_asset(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    use crate::asset_viewer::{Channel, Loaded, load_asset, render_model, texture_view, waveform_image};
    let path = str_param(params, "path").ok_or_else(|| RpcError::invalid_params("`path` is required"))?;
    crate::mesh_source::agent_asset_path(world, "path", path)?;
    let root = crate::mesh_source::project_root(world);
    let library = world
        .get_resource_or_insert_with(crate::mesh_source::MeshLibrary::default)
        .clone();
    let loaded = load_asset(root.as_deref(), &library, path)
        .map_err(|err| RpcError::not_found(err, "check the path"))?;
    let (width, height) = (dim(params, "width", 320), dim(params, "height", 240));
    // Mesh overlays (ADR-7469): `overlay` is one name or a list.
    let overlays: Vec<crate::asset_viewer::MeshOverlay> = match params.get("overlay") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(name)) => vec![name.as_str()],
        Some(Value::Array(names)) => names.iter().map(|n| n.as_str().unwrap_or("")).collect(),
        Some(_) => vec![""],
    }
    .into_iter()
    .map(|name| {
        crate::asset_viewer::MeshOverlay::from_name(name).ok_or_else(|| {
            crate::asset_ops_agent::reasoned(
                "overlay_unknown",
                format!("unknown overlay `{name}` (uv, uv1, normals, collision)"),
            )
        })
    })
    .collect::<Result<_, _>>()?;
    if !overlays.is_empty() && !matches!(loaded, Loaded::Mesh { .. }) {
        return Err(crate::asset_ops_agent::reasoned(
            "overlay_not_mesh",
            format!("{path}: overlays are for meshes"),
        ));
    }
    let (image, info) = match loaded {
        Loaded::None => return Err(RpcError::internal("nothing loaded")),
        Loaded::Mesh { model, lods } => {
            let lod_index = params.get("lod").and_then(Value::as_u64).unwrap_or(0) as usize;
            let lod = lods
                .get(lod_index)
                .ok_or_else(|| RpcError::invalid_params(format!("`lod` must be below {}", lods.len())))?;
            let yaw = params.get("yaw").and_then(Value::as_f64).unwrap_or(0.6) as f32;
            let pitch = params.get("pitch").and_then(Value::as_f64).unwrap_or(0.35) as f32;
            let mut drawn = Vec::new();
            let mut geometries = Vec::new();
            for overlay in &overlays {
                let geometry =
                    crate::asset_viewer::overlay_geometry(root.as_deref(), path, &model, lod, *overlay)
                        .map_err(|refusal| crate::asset_ops_agent::reasoned(refusal.code, refusal.message))?;
                let mut summary = geometry.summary();
                if let Some(object) = summary.as_object_mut() {
                    object.insert("overlay".into(), json!(overlay.name()));
                }
                drawn.push(summary);
                geometries.push(geometry);
            }
            let device = device(world)?;
            // Every level side by side from the same camera: `width` is split across the levels.
            let image = if params.get("side_by_side").and_then(Value::as_bool) == Some(true) {
                if !overlays.is_empty() {
                    return Err(RpcError::invalid_params(
                        "`side_by_side` does not draw overlays: omit `overlay`",
                    ));
                }
                let cell = [(width / lods.len().max(1) as u32).max(16), height];
                let preview_lods: Vec<crate::asset_viewer::ModelLod> =
                    if model.parts.is_empty() && !model.collision_parts.is_empty() {
                        vec![crate::asset_viewer::ModelLod {
                            ratio: 1.0,
                            parts: model.collision_parts.clone(),
                            triangles: 0,
                        }]
                    } else {
                        lods.clone()
                    };
                let cells: Vec<egui::ColorImage> = crate::asset_viewer::render_lod_thumbnails(
                    &device,
                    &preview_lods,
                    (model.aabb_min, model.aabb_max),
                    (yaw, pitch),
                    cell,
                )
                .into_iter()
                .collect::<Option<_>>()
                .ok_or_else(|| RpcError::internal("mesh render failed"))?;
                crate::asset_viewer::lod_strip_image(&cells)
                    .ok_or_else(|| RpcError::internal("mesh render failed"))?
            } else {
                let mut image = render_model(
                    &device,
                    crate::asset_viewer::preview_parts(&model, lod),
                    (model.aabb_min, model.aabb_max),
                    yaw,
                    pitch,
                    [width, height],
                )
                .ok_or_else(|| RpcError::internal("mesh render failed"))?;
                let camera =
                    crate::asset_viewer::OrbitCamera::framing((model.aabb_min, model.aabb_max), yaw, pitch);
                for geometry in &geometries {
                    crate::asset_viewer::paint_overlay(&mut image, &camera, geometry);
                }
                image
            };
            let info = json!({
                "overlays": drawn,
                "kind": "mesh",
                "parts": model.parts.len(),
                "triangles": model.triangles(),
                "vertices": model.vertices(),
                "bounds": [model.aabb_min.to_array(), model.aabb_max.to_array()],
                "lod": lod_index,
                "lods": lods.iter().map(|l| json!({ "ratio": l.ratio, "triangles": l.triangles })).collect::<Vec<_>>(),
                "materials": model.parts.iter().map(crate::asset_viewer::material_summary).collect::<Vec<_>>(),
            });
            (image, info)
        }
        Loaded::Texture(chain) => {
            let mip_index = params.get("mip").and_then(Value::as_u64).unwrap_or(0) as usize;
            let mip = chain
                .get(mip_index)
                .ok_or_else(|| RpcError::invalid_params(format!("`mip` must be below {}", chain.len())))?;
            let channel = match str_param(params, "channel") {
                Some(name) => Channel::from_name(name).ok_or_else(|| {
                    RpcError::invalid_params(format!("unknown channel `{name}` (rgba, r, g, b, a)"))
                })?,
                None => Channel::Rgba,
            };
            let mut info = json!({
                "kind": "texture",
                "width": chain[0].width,
                "height": chain[0].height,
                "mips": chain.iter().map(|m| [m.width, m.height]).collect::<Vec<_>>(),
                "mip": mip_index,
                "channel": channel.name(),
            });
            // The texture viewer's per-target size rows: one per enabled platform target.
            match crate::texture_targets::readout(root.as_deref(), path, &chain[0]) {
                Ok(rows) => info["targets"] = json!(rows),
                Err(note) => {
                    info["targets"] = json!([]);
                    info["targets_note"] = json!(note);
                }
            }
            (texture_view(mip, channel), info)
        }
        Loaded::Sound(sound) => {
            let info = json!({
                "kind": "sound",
                "sample_rate": sound.sample_rate,
                "channels": sound.channels,
                "frames": sound.frames(),
                "seconds": sound.seconds(),
            });
            (waveform_image(&sound, width as usize, height as usize), info)
        }
        // An animation (ADR-7788): the pose of `clip` at `time` seconds, looping.
        Loaded::Animation(preview) => {
            let clip = params.get("clip").and_then(Value::as_u64).unwrap_or(0) as usize;
            let time = params.get("time").and_then(Value::as_f64).unwrap_or(0.0) as f32;
            let visuals = egui::Visuals::dark();
            let image = crate::asset_viewer::anim_frame_image(
                &preview,
                clip,
                time,
                [width as usize, height as usize],
                (visuals.selection.stroke.color, visuals.extreme_bg_color),
            );
            let info = json!({
                "kind": "animation",
                "joints": preview.skeleton.parents.len(),
                "clips": preview
                    .clips
                    .iter()
                    .map(|c| json!({ "name": c.name, "duration": c.duration }))
                    .collect::<Vec<_>>(),
                "clip": clip,
                "time": time,
            });
            (image, info)
        }
    };
    let png = crate::render::viewport_png_base64(&image).map_err(RpcError::internal)?;
    Ok(json!({
        "path": path,
        "width": image.width(),
        "height": image.height(),
        "mime": "image/png",
        "png_base64": png,
        "info": info,
    }))
}

/// `editor.thumbnails`: a batch of small renders on one warm renderer.
fn thumbnails(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    use crate::thumbnails::{ThumbJob, ThumbSubject, ThumbView, ThumbnailRenderer};
    use std::sync::{Mutex, OnceLock};
    static SERVICE: OnceLock<Mutex<Option<ThumbnailRenderer>>> = OnceLock::new();
    let specs = params
        .get("jobs")
        .and_then(Value::as_array)
        .filter(|jobs| !jobs.is_empty())
        .ok_or_else(|| RpcError::invalid_params("`jobs` (a non-empty array) is required"))?;
    if specs.len() > 256 {
        return Err(RpcError::invalid_params("at most 256 jobs per call"));
    }
    let default_size = params.get("size").and_then(Value::as_u64).unwrap_or(128);
    let root = crate::mesh_source::project_root(world);
    let library = world
        .get_resource_or_insert_with(crate::mesh_source::MeshLibrary::default)
        .clone();
    let mut jobs = Vec::with_capacity(specs.len());
    for (index, spec) in specs.iter().enumerate() {
        let subject = match (
            str_param(spec, "path"),
            spec.get("entity").and_then(Value::as_u64),
        ) {
            (Some(path), None) => ThumbSubject::Model({
                crate::mesh_source::agent_asset_path(world, "jobs[].path", path)?;
                library
                    .model(root.as_deref(), path)
                    .map_err(|err| RpcError::not_found(format!("job {index}: {err}"), "check the path"))?
            }),
            (None, Some(bits)) => ThumbSubject::Entity(
                crate::command::entity_from_bits(bits)
                    .filter(|e| world.get_entity(*e).is_ok())
                    .ok_or_else(|| RpcError::invalid_params(format!("job {index}: no entity {bits}")))?,
            ),
            _ => {
                return Err(RpcError::invalid_params(format!(
                    "job {index}: give exactly one of `path` or `entity`"
                )));
            }
        };
        let view = match (
            spec.get("yaw").and_then(Value::as_f64),
            spec.get("pitch").and_then(Value::as_f64),
        ) {
            (None, None) => match str_param(spec, "view") {
                Some(name) => ThumbView::Kind(ViewKind::from_name(name).ok_or_else(|| {
                    RpcError::invalid_params(format!(
                        "job {index}: unknown view `{name}` (perspective, top, front, side)"
                    ))
                })?),
                None => ThumbView::Kind(ViewKind::Perspective),
            },
            (yaw, pitch) => ThumbView::Angles {
                yaw: yaw.unwrap_or(0.0) as f32,
                pitch: pitch.unwrap_or(0.0) as f32,
            },
        };
        let debug = match str_param(spec, "debug") {
            Some(name) => regia_render::DebugView::mode_from_name(name).ok_or_else(|| {
                RpcError::invalid_params(format!(
                    "job {index}: unknown debug mode `{name}` (lit, wireframe)"
                ))
            })?,
            None => regia_render::DebugViewMode::Lit,
        };
        let size = spec
            .get("size")
            .and_then(Value::as_u64)
            .unwrap_or(default_size)
            .clamp(
                u64::from(crate::thumbnails::MIN_SIZE),
                u64::from(crate::thumbnails::MAX_SIZE),
            );
        jobs.push(ThumbJob {
            model: subject,
            view,
            size: size as u32,
            debug,
        });
    }
    let device = device(world)?;
    let mut service = SERVICE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if service
        .as_ref()
        .is_none_or(|renderer| renderer.device().device_id() != device.device_id())
    {
        *service = Some(ThumbnailRenderer::new(&device));
    }
    let renderer = service
        .as_mut()
        .ok_or_else(|| RpcError::internal("thumbnail renderer missing"))?;
    let images = renderer.render_in(world, &jobs);
    let stats = renderer.stats();
    let mut out = Vec::with_capacity(images.len());
    for (index, image) in images.iter().enumerate() {
        out.push(json!({
            "index": index,
            "width": image.width(),
            "height": image.height(),
            "mime": "image/png",
            "png_base64": crate::render::viewport_png_base64(image).map_err(RpcError::internal)?,
        }));
    }
    Ok(json!({
        "images": out,
        "stats": {
            "jobs": stats.jobs,
            "rendered": stats.rendered,
            "failed": stats.failed,
            "sizes": stats.sizes,
            "cpu_ms": stats.cpu_ms,
            "pipelines_created": stats.counters.pipelines,
            "bind_groups_created": stats.counters.bind_groups,
            "textures_created": stats.counters.textures,
            "buffers_created": stats.counters.buffers,
        },
    }))
}

/// `editor.spawn_gltf_hierarchy`.
fn spawn_gltf_hierarchy(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path = str_param(params, "path").ok_or_else(|| RpcError::invalid_params("`path` is required"))?;
    let flag = |name: &str, default: bool| params.get(name).and_then(Value::as_bool).unwrap_or(default);
    let opts = crate::gltf_hierarchy::GltfSpawnOptions {
        editor_only: flag("editor_only", false),
        keep_sockets: flag("keep_sockets", true),
        skins: flag("skins", true),
        root_name: str_param(params, "root_name").map(str::to_string),
        show_collision: flag("show_collision", false),
        lights: flag("lights", true),
        ..crate::gltf_hierarchy::GltfSpawnOptions::default()
    };
    let full = crate::mesh_source::agent_asset_path(world, "path", path)?;
    let spawned = crate::gltf_hierarchy::spawn_gltf_hierarchy(world, &full, &opts)
        .map_err(|err| RpcError::not_found(err, "check the path; glTF/GLB only"))?;
    let nodes: Vec<Value> = spawned
        .nodes
        .iter()
        .map(|node| {
            json!({
                "name": node.name,
                "gltf_index": node.gltf_index,
                "entity": node.entity.to_bits(),
                "parent": node.parent.map(Entity::to_bits),
                "triangles": node.triangles,
                "materials": node.materials,
                "socket": node.is_socket,
                "collision": node.is_collision,
                "skin": node.skin,
            })
        })
        .collect();
    let report = &spawned.report;
    Ok(json!({
        "path": path,
        "root": spawned.root.to_bits(),
        "nodes": nodes,
        "report": {
            "nodes": report.nodes,
            "mesh_entities": report.mesh_entities,
            "instances": report.instances,
            "lights": report.lights,
            "skinned_meshes": report.skinned_meshes,
            "sockets": report.sockets,
            "collision_nodes": report.collision_nodes,
            "hidden_collision_meshes": report.hidden_collision_meshes,
            "skeletons": report.skeletons,
            "joints": report.joints,
            "triangles": report.triangles,
            "duplicate_names": report.duplicate_names,
            "warnings": report.warnings,
        },
        "undoable": false,
    }))
}

/// `editor.collision_layer` (ADR-1658): the `collision_*` meshes of a glTF, kept by the loader option.
fn collision_layer(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path = str_param(params, "path").ok_or_else(|| RpcError::invalid_params("`path` is required"))?;
    let full = crate::mesh_source::agent_asset_path(world, "path", path)?;
    let library = world
        .get_resource_or_insert_with(crate::mesh_source::MeshLibrary::default)
        .clone();
    let options = crate::mesh_source::GltfLoadOptions {
        keep_collision_nodes: true,
    };
    let model = crate::mesh_source::load_gltf_model_with_options(
        &full,
        &library.default_material(),
        &|_| true,
        options,
    )
    .map_err(|err| {
        RpcError::not_found(
            err,
            "check the path; glTF/GLB with visible or collision triangles",
        )
    })?;
    let (mut min, mut max) = (Vec3::splat(f32::MAX), Vec3::splat(f32::MIN));
    for part in &model.collision_parts {
        for vertex in &part.mesh.vertices {
            let p = Vec3::from_array(vertex.position);
            min = min.min(p);
            max = max.max(p);
        }
    }
    let triangles: usize = model
        .collision_parts
        .iter()
        .map(|p| p.mesh.indices.len() / 3)
        .sum();
    let vertices: usize = model.collision_parts.iter().map(|p| p.mesh.vertices.len()).sum();
    let bounds = if triangles == 0 {
        Value::Null
    } else {
        json!({ "min": min.to_array(), "max": max.to_array() })
    };
    Ok(json!({
        "path": path,
        "has_collision": triangles > 0,
        "collision_triangles": triangles,
        "collision_vertices": vertices,
        "collision_bounds": bounds,
        "render_triangles": model.triangles(),
        "undoable": false,
    }))
}

/// `editor.play_sound`.
fn play_sound(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path = str_param(params, "path").ok_or_else(|| RpcError::invalid_params("`path` is required"))?;
    let full = crate::mesh_source::agent_asset_path(world, "path", path)?;
    let bytes = std::fs::read(&full)
        .map_err(|err| RpcError::not_found(format!("{}: {err}", full.display()), "check the path"))?;
    let sound = crate::asset_viewer::decode_sound(&bytes, path).map_err(RpcError::invalid_params)?;
    crate::asset_viewer::play_sound(&sound).map_err(RpcError::internal)?;
    Ok(json!({ "path": path, "seconds": sound.seconds(), "queued": true }))
}

/// The viewport and asset-viewer methods.
#[must_use]
#[allow(clippy::too_many_lines)] // a schema table
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.capture_viewport",
                tool: "capture_viewport",
                description: "Render a viewport pane through the runtime frame path (real meshes, \
                    materials, lights, sky, post at the chosen quality preset) with the editor \
                    overlays (grid, icons, bounds, selection outline, gizmo) and return a PNG, \
                    measurements and the frame's statistics. Headless.",
                params: &[
                    P_WIDTH,
                    P_HEIGHT,
                    P_VIEW,
                    ParamSchema {
                        name: "pane",
                        kind: "integer",
                        required: false,
                        description: "Pane index (0-3) to capture directly; overrides view lookup when set.",
                    },
                    P_QUALITY,
                    ParamSchema {
                        name: "game_view",
                        kind: "boolean",
                        required: false,
                        description: "Hide every editor helper for this call (what the game shows).",
                    },
                    ParamSchema {
                        name: "warm_frames",
                        kind: "number",
                        required: false,
                        description: "Frames rendered before the kept one (temporal presets converge). 0..=16.",
                    },
                    ParamSchema {
                        name: "debug_view",
                        kind: "string",
                        required: false,
                        description: "Debug view mode: lit (default), wireframe (mesh edges over the lit frame), \
                            uv_checker, texel_density (blue under, green within, red over), material_id \
                            (false colour per material; the legend is in info.debug_legend), image_light \
                            (the image-based light alone), image_light_occlusion (what occludes it), lightmap_density (a checker per lightmap texel, colored by its density scale), lightmap_only (the lightmap's light alone), lightmap_invalid (the texels the bake filled), or (ADR-7211) unlit, normals, base_color, roughness, metallic, ambient_occlusion, overdraw, light_complexity, shadow_cascades, lod_color, motion_vectors, mip_level.",
                    },
                    ParamSchema {
                        name: "tile_m",
                        kind: "number",
                        required: false,
                        description: "uv_checker: edge of one checker cell in meters of surface (default 0.25; 0 or less lays the checker out in UV space).",
                    },
                    ParamSchema {
                        name: "target_px_per_m",
                        kind: "number",
                        required: false,
                        description: "texel_density: target texture pixels per meter (default 512).",
                    },
                    ParamSchema {
                        name: "tolerance",
                        kind: "number",
                        required: false,
                        description: "texel_density: allowed relative deviation from the target (default 0.1 = 10 percent).",
                    },
                    crate::pie_worlds::P_CLIENT,
                ],
                result: "{ width, height, mime, png_base64, tiles, multiple, view, sky_luminance, sky_blue_bias, lit_peak, \
                    shading_range, selection_highlight, grid_pixels, gizmo_axes, taau, profile, quality, info, reference } \
                    (with client: { client, width, height, mime, png_base64, view, possessed, render_us })",
                mutating: false,
                permission: Permission::Read,
            },
            capture_viewport as Handler,
        ),
        (
            MethodSchema {
                name: "editor.set_reference",
                tool: "set_reference",
                description: "Draw a reference image (concept ghost) in a viewport pane, in the live \
                    panel and in every capture of that pane. Modes: behind (replaces the background \
                    under the scene), over (alpha blend), difference (|scene - reference|), \
                    silhouette (the reference subject's outline). Unnamed fields keep the pane's \
                    current reference values.",
                params: &[
                    P_VIEW,
                    ParamSchema {
                        name: "png_base64",
                        kind: "string",
                        required: false,
                        description: "The image (PNG or JPEG) as standard base64. Alpha masks it.",
                    },
                    ParamSchema {
                        name: "path",
                        kind: "string",
                        required: false,
                        description: "An image file on the machine running the editor (used when png_base64 is absent).",
                    },
                    ParamSchema {
                        name: "mode",
                        kind: "string",
                        required: false,
                        description: "behind, over (default), difference or silhouette.",
                    },
                    ParamSchema {
                        name: "opacity",
                        kind: "number",
                        required: false,
                        description: "0..1, default 0.5.",
                    },
                    ParamSchema {
                        name: "rect_uv",
                        kind: "array",
                        required: false,
                        description: "[u0, v0, u1, v1]: the pane rectangle (0..1, origin top-left) the image is stretched into. Default [0,0,1,1].",
                    },
                ],
                result: "{ mode, opacity, rect_uv, width, height }",
                mutating: true,
                permission: Permission::EditScene,
            },
            set_reference as Handler,
        ),
        (
            MethodSchema {
                name: "editor.clear_reference",
                tool: "clear_reference",
                description: "Remove the reference image of a pane (all panes when `view` is absent).",
                params: &[P_VIEW],
                result: "{ cleared }",
                mutating: true,
                permission: Permission::EditScene,
            },
            clear_reference as Handler,
        ),
        (
            MethodSchema {
                name: "editor.get_reference",
                tool: "get_reference",
                description: "The reference image settings of a pane (`reference: null` when none).",
                params: &[P_VIEW],
                result: "{ reference: { mode, opacity, rect_uv, width, height } | null }",
                mutating: false,
                permission: Permission::Read,
            },
            get_reference as Handler,
        ),
        (
            MethodSchema {
                name: "editor.set_matcap",
                tool: "set_matcap",
                description: "Select matcap viewport mode and/or the active matcap texture for the session \
                    (built-in preset or custom image; ADR-15975). Lights, exposure and post effects are \
                    bypassed in matcap mode.",
                params: &[
                    ParamSchema {
                        name: "pane",
                        kind: "integer",
                        required: false,
                        description: "Pane index 0..=3 (defaults to perspective or active pane).",
                    },
                    P_VIEW,
                    ParamSchema {
                        name: "enabled",
                        kind: "boolean",
                        required: false,
                        description: "true switches the pane to matcap view; false switches back to lit.",
                    },
                    ParamSchema {
                        name: "view_mode",
                        kind: "string",
                        required: false,
                        description: "Explicit viewport view mode (e.g. matcap or lit); overrides enabled.",
                    },
                    ParamSchema {
                        name: "preset",
                        kind: "string",
                        required: false,
                        description: "Built-in matcap preset: clay, grey_clay, ceramic, chrome or normal.",
                    },
                    ParamSchema {
                        name: "path",
                        kind: "string",
                        required: false,
                        description: "Path to a user-chosen matcap image (PNG/JPEG/WebP/BMP/TGA) for the session.",
                    },
                    ParamSchema {
                        name: "png_base64",
                        kind: "string",
                        required: false,
                        description: "Standard base64-encoded matcap image (PNG/JPEG/WebP/BMP/TGA) for the session.",
                    },
                    ParamSchema {
                        name: "label",
                        kind: "string",
                        required: false,
                        description: "Optional display label for a custom session matcap.",
                    },
                ],
                result: "{ pane, view_mode, matcap: { kind, preset, label, width, height }, presets }",
                mutating: true,
                permission: Permission::EditScene,
            },
            set_matcap as Handler,
        ),
        (
            MethodSchema {
                name: "editor.get_matcap",
                tool: "get_matcap",
                description: "The active matcap viewport mode, current matcap source (built-in preset or session-custom image) and available built-in presets (ADR-15975).",
                params: &[
                    ParamSchema {
                        name: "pane",
                        kind: "integer",
                        required: false,
                        description: "Pane index 0..=3.",
                    },
                    P_VIEW,
                ],
                result: "{ pane, view_mode, matcap: { kind, preset, label, width, height }, presets }",
                mutating: false,
                permission: Permission::Read,
            },
            get_matcap as Handler,
        ),
        (
            MethodSchema {
                name: "editor.set_viewport",
                tool: "set_viewport",
                description: "Set viewport display: show flags, quality preset, layout (1-4 panes), \
                    game view, play-mode possession, and camera navigation (invert, speed, orbit around selection, \
                    zoom toward cursor, navigation preset, field of view, clip planes).",
                params: &[
                    ParamSchema {
                        name: "grid",
                        kind: "boolean",
                        required: false,
                        description: "Reference grid (per pane).",
                    },
                    ParamSchema {
                        name: "origin",
                        kind: "boolean",
                        required: false,
                        description: "World-origin axis marker (per pane).",
                    },
                    ParamSchema {
                        name: "labels",
                        kind: "boolean",
                        required: false,
                        description: "Selection name labels.",
                    },
                    ParamSchema {
                        name: "realtime",
                        kind: "boolean",
                        required: false,
                        description: "Render every frame.",
                    },
                    ParamSchema {
                        name: "overlay_blur",
                        kind: "number",
                        required: false,
                        description: "Frosted backing under the overlay chips (stats block, view label): Gaussian sigma in points, 0 to 64; 0 is off, the default.",
                    },
                    ParamSchema {
                        name: "icons",
                        kind: "boolean",
                        required: false,
                        description: "Light/camera/decal/audio icons.",
                    },
                    ParamSchema {
                        name: "bounds",
                        kind: "boolean",
                        required: false,
                        description: "Selection bounds, light ranges, frustums.",
                    },
                    ParamSchema {
                        name: "outline",
                        kind: "boolean",
                        required: false,
                        description: "Selection outline.",
                    },
                    ParamSchema {
                        name: "proxies",
                        kind: "boolean",
                        required: false,
                        description: "Proxy cubes for entities with nothing to draw.",
                    },
                    ParamSchema {
                        name: "stats",
                        kind: "boolean",
                        required: false,
                        description: "Stats overlay.",
                    },
                    ParamSchema {
                        name: "info",
                        kind: "boolean",
                        required: false,
                        description: "Information overlay of the pane: camera position and rotation, render \
                            resolution and view mode, as selectable text (editor.viewport_info, ADR-14912). Default false.",
                    },
                    ParamSchema {
                        name: "preview_light",
                        kind: "boolean",
                        required: false,
                        description: "Preview sun when the level has none.",
                    },
                    ParamSchema {
                        name: "colliders",
                        kind: "boolean",
                        required: false,
                        description: "Every collider's outline (off by default; ADR-7217).",
                    },
                    ParamSchema {
                        name: "colliders_selected",
                        kind: "boolean",
                        required: false,
                        description: "With colliders on, outline only the selected entities' colliders (and their \
                            descendants') and leave out contact lines (off by default; ADR-13310).",
                    },
                    ParamSchema {
                        name: "light_radii",
                        kind: "boolean",
                        required: false,
                        description: "Every point light's radius and spot light's cone (off by default; ADR-7217).",
                    },
                    ParamSchema {
                        name: "paths",
                        kind: "boolean",
                        required: false,
                        description: "Draw remaining AI navigation paths, including in play views.",
                    },
                    ParamSchema {
                        name: "lockstep",
                        kind: "boolean",
                        required: false,
                        description: "Draw play's deterministic-index debug frame (Show ▸ Lockstep; what is drawn is sim.det_debug_draw's switch; off by default; ADR-8562).",
                    },
                    ParamSchema {
                        name: "navigation",
                        kind: "boolean",
                        required: false,
                        description: "The baked nav mesh's polygon outlines and off-mesh links (Show ▸ Navigation; off by default; ADR-7468).",
                    },
                    ParamSchema {
                        name: "post_volumes",
                        kind: "boolean",
                        required: false,
                        description: "Every post volume's shape and blend band (Show ▸ Post volumes; off by default; ADR-7593).",
                    },
                    ParamSchema {
                        name: "audio",
                        kind: "boolean",
                        required: false,
                        description: "Audio gizmos: emitter markers; ranges, cones and reverb zones of the selection.",
                    },
                    ParamSchema {
                        name: "fog",
                        kind: "boolean",
                        required: false,
                        description: "The fog of war debug view: watchers' sight circles, the fog grid outline, the texture and the viewer team picker (Show ▸ Fog of war; off by default).",
                    },
                    ParamSchema {
                        name: "game_view",
                        kind: "boolean",
                        required: false,
                        description: "Hide every editor helper.",
                    },
                    ParamSchema {
                        name: "possessed",
                        kind: "boolean",
                        required: false,
                        description: "In play, look through the game camera.",
                    },
                    ParamSchema {
                        name: "quality",
                        kind: "string",
                        required: false,
                        description: "Quality preset name.",
                    },
                    ParamSchema {
                        name: "layout",
                        kind: "string",
                        required: false,
                        description: "single, quad, side_by_side, stacked or one_large_two (ADR-7755); 2d shows the 2D scene \
                            view (one front orthographic pane, remembered per project), 3d goes back to the 3D panes.",
                    },
                    // Camera navigation (ADR-7755, `crate::camera_nav_agent`).
                    ParamSchema {
                        name: "invert",
                        kind: "object",
                        required: false,
                        description: "Invert axes: any of orbit_x, orbit_y, pan_x, pan_y, fly_y, wheel as booleans.",
                    },
                    ParamSchema {
                        name: "speed",
                        kind: "number",
                        required: false,
                        description: "Fly speed, m/s (0.5 to 500).",
                    },
                    ParamSchema {
                        name: "speed_step",
                        kind: "integer",
                        required: false,
                        description: "Fly speed by the toolbar slider's step, 1 to 8 (0.75 to 96 m/s, doubling).",
                    },
                    ParamSchema {
                        name: "speed_with_distance",
                        kind: "boolean",
                        required: false,
                        description: "The fly speed scales with the distance to the orbit target.",
                    },
                    ParamSchema {
                        name: "orbit_selection",
                        kind: "boolean",
                        required: false,
                        description: "Orbit around the selection's center without framing it.",
                    },
                    ParamSchema {
                        name: "zoom_to_cursor",
                        kind: "boolean",
                        required: false,
                        description: "The wheel zooms toward the point under the pointer (default true).",
                    },
                    ParamSchema {
                        name: "navigation_preset",
                        kind: "string",
                        required: false,
                        description: "regia_default, three_button or numpad.",
                    },
                    ParamSchema {
                        name: "fov",
                        kind: "number",
                        required: false,
                        description: "The perspective camera's (or addressed `pane`'s when `pane` is given) vertical field of view, degrees (20 to 120).",
                    },
                    ParamSchema {
                        name: "near",
                        kind: "number",
                        required: false,
                        description: "The perspective camera's (or addressed `pane`'s when `pane` is given) near clip plane, m (0.001 to 100; far at least ten times near).",
                    },
                    ParamSchema {
                        name: "far",
                        kind: "number",
                        required: false,
                        description: "The perspective camera's (or addressed `pane`'s when `pane` is given) far clip plane, m (1 to 100000).",
                    },
                    ParamSchema {
                        name: "guides",
                        kind: "object",
                        required: false,
                        description: "Composition guides over the perspective pane (ADR-7768): { thirds, center, safe_areas (booleans), letterbox (2.39:1, 1.85:1, 16:9, 4:3, 1:1, 9:16, an aspect number, or null) }; keys left out keep their value.",
                    },
                    ParamSchema {
                        name: "pane",
                        kind: "integer",
                        required: false,
                        description: "The pane (0-3) per-pane display, quality, show flags and (when given) camera navigation fields apply to; default the active pane for display/quality/show and the perspective pane for camera navigation (ADR-7770, ADR-14089).",
                    },
                    ParamSchema {
                        name: "view_mode",
                        kind: "string",
                        required: false,
                        description: "The pane's view mode: lit, unlit, wireframe_only, lit_wireframe, lighting_only, light_complexity, overdraw, scatter_lod (colors each scatter instance by mesh LOD, fade, or impostor), or a renderer buffer view name (base_color, normals, ...).",
                    },
                    ParamSchema {
                        name: "icon_filters",
                        kind: "object",
                        required: false,
                        description: "Per-kind icon switches of the pane: { lights, cameras, audio, decals, player_starts, match_rules, colliders, captures, volumes, nav, splines }: bool. false is the hidden state; true restores the kind's shown or x-ray state.",
                    },
                    ParamSchema {
                        name: "icon_states",
                        kind: "object",
                        required: false,
                        description: "Per-kind icon states of the pane (ADR-14912): { kind: \"shown\" | \"xray\" | \"hidden\" }. \
                            Shown helpers are hidden where scene geometry is in front of them; x-ray helpers draw through \
                            geometry and on top. Default xray for every kind but splines (shown).",
                    },
                    ParamSchema {
                        name: "icon_size",
                        kind: "number",
                        required: false,
                        description: "Icon size of the pane, percent (50-200).",
                    },
                    ParamSchema {
                        name: "icon_opacity",
                        kind: "number",
                        required: false,
                        description: "Icon opacity of the pane, percent (10-100).",
                    },
                    ParamSchema {
                        name: "exposure",
                        kind: "string",
                        required: false,
                        description: "The pane's exposure: auto, fixed (with exposure_ev) or level_band.",
                    },
                    ParamSchema {
                        name: "exposure_ev",
                        kind: "number",
                        required: false,
                        description: "The fixed EV100 (-4 to 20); alone it also selects fixed.",
                    },
                    ParamSchema {
                        name: "screen_percentage",
                        kind: "number",
                        required: false,
                        description: "The pane's internal render scale, percent (25-200); the upscaler brings it to the pane size.",
                    },
                    ParamSchema {
                        name: "level_audio",
                        kind: "boolean",
                        required: false,
                        description: "The pane's camera is the listener of the level's sound emitters in edit mode \
                            (editor.level_audio, ADR-12904). View state. Default false.",
                    },
                    ParamSchema {
                        name: "level_doppler",
                        kind: "boolean",
                        required: false,
                        description: "Level audio heard from the pane shifts pitch with camera and emitter motion \
                            (each emitter's doppler_factor). Default false.",
                    },
                    ParamSchema {
                        name: "gizmo_hidden",
                        kind: "boolean",
                        required: false,
                        description: "Hide the transform gizmo in the pane (the gizmo.toggle_pane command); \
                            the keyboard transforms still run there. Default false.",
                    },
                    ParamSchema {
                        name: "ai_bt",
                        kind: "boolean",
                        required: false,
                        description: "Show behavior-tree leaf names in the world (ADR-8463). Default false.",
                    },
                    ParamSchema {
                        name: "ai_state_tree",
                        kind: "boolean",
                        required: false,
                        description: "Show the active state-tree state in the world (ADR-8463). Default false.",
                    },
                    ParamSchema {
                        name: "ai_goap",
                        kind: "boolean",
                        required: false,
                        description: "Show the GOAP plan step and goal in the world (ADR-8463). Default false.",
                    },
                    ParamSchema {
                        name: "ai_squad",
                        kind: "boolean",
                        required: false,
                        description: "Show squad lines and role letters in the world (ADR-8463). Default false.",
                    },
                    ParamSchema {
                        name: "ai_formation",
                        kind: "boolean",
                        required: false,
                        description: "Show formation slots in the world (ADR-8463). Default false.",
                    },
                    ParamSchema {
                        name: "ai_move_to",
                        kind: "boolean",
                        required: false,
                        description: "Show MoveTo targets and the remaining path in the world (ADR-8463). Default false.",
                    },
                    ParamSchema {
                        name: "ai_blackboard",
                        kind: "boolean",
                        required: false,
                        description: "Show watched blackboard keys in the world (ADR-8463). Default false.",
                    },
                    ParamSchema {
                        name: "mesh_normals",
                        kind: "boolean",
                        required: false,
                        description: "Draw the selected meshes' vertex normals (at most 8192 vertices a frame \
                            across the selection; more draws every n-th vertex). Hidden in game view. Default false.",
                    },
                    ParamSchema {
                        name: "mesh_tangents",
                        kind: "boolean",
                        required: false,
                        description: "Draw the selected meshes' vertex tangents (same cap). Default false.",
                    },
                    ParamSchema {
                        name: "mesh_vertices",
                        kind: "boolean",
                        required: false,
                        description: "Draw a small cross on each selected mesh vertex (same cap). Default false.",
                    },
                    ParamSchema {
                        name: "mesh_pivots",
                        kind: "boolean",
                        required: false,
                        description: "Draw each selected entity's local X, Y and Z axes from its origin. Default false.",
                    },
                    ParamSchema {
                        name: "lod",
                        kind: "string",
                        required: false,
                        description: "The pane's level of detail: \"auto\" (default) or a level index 0-7 (string \
                            or integer). A fixed level draws every mesh with a level-of-detail chain at that level \
                            (clamped to its last), shown by the lod_color view, and badges the pane. View state.",
                    },
                ],
                result: "{ grid, labels, realtime, quality, layout, icons, bounds, outline, proxies, stats, info, \
                    preview_light, colliders, colliders_selected, light_radii, navigation, paths, lockstep, post_volumes, audio, overlay_blur, game_view, possessed, \
                    invert, speed, speed_step, speed_with_distance, orbit_selection, zoom_to_cursor, navigation_preset, \
                    fov, near, far, guides, \
                    pane, view_mode, icon_filters, icon_states, icon_size, icon_opacity, exposure, exposure_ev, screen_percentage, \
                    level_audio, level_doppler, gizmo_hidden, \
                    ai_bt, ai_state_tree, ai_goap, ai_squad, ai_formation, ai_move_to, ai_blackboard, \
                    mesh_normals, mesh_tangents, mesh_vertices, mesh_pivots, lod }",
                mutating: false,
                permission: Permission::Read,
            },
            set_viewport as Handler,
        ),
        (
            MethodSchema {
                name: "editor.pick",
                tool: "pick",
                description: "The entity under a pixel of a pane, from the GPU entity-id buffer \
                    (pixel-exact on the rendered meshes) and the terrain heightfield; without a GPU (or \
                    with `cpu`) a ray against each mesh's BVH and the terrain. Locked entities are not picked. \
                    In the 2D scene view: the front-most sprite whose texel under the pixel is at least half \
                    opaque, a repeated click on the same pixel cycles through the overlapping sprites, and `box` \
                    selects every sprite meeting the rectangle.",
                params: &[
                    ParamSchema {
                        name: "x",
                        kind: "number",
                        required: true,
                        description: "Pixel x in the width×height frame.",
                    },
                    ParamSchema {
                        name: "y",
                        kind: "number",
                        required: true,
                        description: "Pixel y.",
                    },
                    P_WIDTH,
                    P_HEIGHT,
                    P_VIEW,
                    ParamSchema {
                        name: "select",
                        kind: "boolean",
                        required: false,
                        description: "Also select the hit.",
                    },
                    ParamSchema {
                        name: "cpu",
                        kind: "boolean",
                        required: false,
                        description: "Use the CPU ray pick (mesh BVH) even with a GPU.",
                    },
                    ParamSchema {
                        name: "box",
                        kind: "array",
                        required: false,
                        description: "2D scene view: the opposite corner [x2, y2] of a box select from (x, y).",
                    },
                ],
                result: "{ entity, name, position, terrain, method } or { entity: null, method }; in the 2D view \
                    { entity, name, point, candidates, view, method } or with box { entity, entities, box, method }",
                mutating: false,
                permission: Permission::Read,
            },
            pick as Handler,
        ),
        (
            MethodSchema {
                name: "editor.pick_hit",
                tool: "pick_hit",
                description: "The surface under a pixel of a pane: the mesh entity (and the owner a click \
                    selects), the triangle index and its vertex indices, barycentric weights, the world \
                    hit point, the face normal (front side, world space), the interpolated vertex \
                    normal, the distance and whether the front face was hit. The GPU id buffer names \
                    the entity; a CPU ray cast against its triangles (skinned meshes with their current \
                    palette) refines it. Terrain is not included (use editor.pick).",
                params: &[
                    ParamSchema {
                        name: "x",
                        kind: "number",
                        required: true,
                        description: "Pixel x in the width×height frame.",
                    },
                    ParamSchema {
                        name: "y",
                        kind: "number",
                        required: true,
                        description: "Pixel y.",
                    },
                    P_WIDTH,
                    P_HEIGHT,
                    P_VIEW,
                    ParamSchema {
                        name: "cull",
                        kind: "string",
                        required: false,
                        description: "none (default: both faces, like the id buffer) or back (front faces only).",
                    },
                ],
                result: "{ entity, name, owner, owner_name, position, normal, smooth_normal, triangle, indices, \
                    barycentric, distance, front_face } or { entity: null }",
                mutating: false,
                permission: Permission::Read,
            },
            pick_hit as Handler,
        ),
        (
            MethodSchema {
                name: "editor.set_render_override",
                tool: "set_render_override",
                description: "Set or clear an entity's RenderOverride: tint (base colour multiplier), \
                    emissive (display-referred glow), alpha (ghost, drawn blended), xray (drawn through \
                    what is in front) and unlit. Applies to the entity's descendants and model parts \
                    without their own. Materials are not cloned. Not undoable.",
                params: &[
                    ParamSchema {
                        name: "sort_bias",
                        kind: "number",
                        required: false,
                        description: "Signed 32-bit blend draw order: lower draws first; depth sorts within each order. Default 0.",
                    },
                    ParamSchema {
                        name: "entity",
                        kind: "number",
                        required: true,
                        description: "Entity bits.",
                    },
                    ParamSchema {
                        name: "tint",
                        kind: "array",
                        required: false,
                        description: "[r, g, b, a] linear 0-1; a multiplies the coverage.",
                    },
                    ParamSchema {
                        name: "emissive",
                        kind: "array",
                        required: false,
                        description: "[r, g, b] display-referred 0-1, added on top of the lit colour.",
                    },
                    ParamSchema {
                        name: "alpha",
                        kind: "number",
                        required: false,
                        description: "Coverage 0-1 (ghost). Below 1 the entity draws alpha-blended.",
                    },
                    ParamSchema {
                        name: "xray",
                        kind: "boolean",
                        required: false,
                        description: "Draw on top of everything (depth test off), blended.",
                    },
                    ParamSchema {
                        name: "unlit",
                        kind: "boolean",
                        required: false,
                        description: "Show the (tinted) base colour without lighting.",
                    },
                    ParamSchema {
                        name: "clear",
                        kind: "boolean",
                        required: false,
                        description: "Remove the override (the other fields are ignored).",
                    },
                ],
                result: "{ entity, name, override: { tint, emissive, alpha, xray, unlit, blends, sort_bias } | null, undoable }",
                mutating: true,
                permission: Permission::EditScene,
            },
            set_render_override as Handler,
        ),
        (
            MethodSchema {
                name: "editor.box_select",
                tool: "box_select",
                description: "Select the entities inside a pixel rectangle of a pane (GPU id buffer; the CPU \
                    bounds fallback with cpu or without an adapter) under the box select mode: touching, \
                    enclosed or by drag direction, optionally with hidden-behind objects. Locked entities are skipped.",
                params: &[
                    ParamSchema {
                        name: "x0",
                        kind: "number",
                        required: true,
                        description: "Corner x.",
                    },
                    ParamSchema {
                        name: "y0",
                        kind: "number",
                        required: true,
                        description: "Corner y.",
                    },
                    ParamSchema {
                        name: "x1",
                        kind: "number",
                        required: true,
                        description: "Opposite corner x.",
                    },
                    ParamSchema {
                        name: "y1",
                        kind: "number",
                        required: true,
                        description: "Opposite corner y.",
                    },
                    P_WIDTH,
                    P_HEIGHT,
                    P_VIEW,
                    ParamSchema {
                        name: "mode",
                        kind: "string",
                        required: false,
                        description: "set (default), add, subtract or toggle.",
                    },
                    P_SELECT_MODE,
                    P_OCCLUDED,
                    P_REGION_CPU,
                ],
                result: REGION_RESULT,
                mutating: false,
                permission: Permission::Read,
            },
            box_select as Handler,
        ),
        (
            MethodSchema {
                name: "editor.lasso_select",
                tool: "lasso_select",
                description: "Select the entities inside a freehand polygon of a pane (GPU id buffer, \
                    pixel centers, even-odd rule); the viewport's lasso (hold L while dragging, or the \
                    selection.toggle_lasso command), under the same box select mode as editor.box_select. \
                    Locked entities are skipped.",
                params: &[
                    ParamSchema {
                        name: "points",
                        kind: "array",
                        required: true,
                        description: "The outline, [[x, y], ...] in pane pixels (3 or more; closed implicitly).",
                    },
                    P_WIDTH,
                    P_HEIGHT,
                    P_VIEW,
                    ParamSchema {
                        name: "mode",
                        kind: "string",
                        required: false,
                        description: "set (default), add, subtract or toggle (Shift, Ctrl+Shift and Ctrl in the viewport).",
                    },
                    P_SELECT_MODE,
                    P_OCCLUDED,
                    P_REGION_CPU,
                ],
                result: REGION_RESULT,
                mutating: false,
                permission: Permission::Read,
            },
            lasso_select as Handler,
        ),
        (
            MethodSchema {
                name: "editor.focus",
                tool: "focus",
                description: "Frame entities (default: the selection) in the perspective camera by their bounds.",
                params: &[ParamSchema {
                    name: "entities",
                    kind: "array",
                    required: false,
                    description: "Entity ids.",
                }],
                result: "{ target, distance, yaw, pitch, eye }",
                mutating: false,
                permission: Permission::Read,
            },
            focus as Handler,
        ),
        (
            MethodSchema {
                name: "editor.bookmark",
                tool: "bookmark",
                description: "Camera bookmarks (Ctrl+digit stores, Shift+digit recalls in the panel; bare 1-4 are view presets).",
                params: &[
                    ParamSchema {
                        name: "action",
                        kind: "string",
                        required: false,
                        description: "set, recall or list (default).",
                    },
                    ParamSchema {
                        name: "slot",
                        kind: "number",
                        required: false,
                        description: "0-9.",
                    },
                ],
                result: "{ slot, camera } or { bookmarks }",
                mutating: false,
                permission: Permission::Read,
            },
            bookmark as Handler,
        ),
        (
            MethodSchema {
                name: "editor.viewport_stats",
                tool: "viewport_stats",
                description: "Live viewport statistics: fps, median frame time, hitch count, and the last \
                    pane render's draws, GPU time per pass and frame-path counters.",
                params: &[],
                result: "{ fps, median_frame_ms, hitches, frames, last, lines, pane }",
                mutating: false,
                permission: Permission::Read,
            },
            viewport_stats as Handler,
        ),
        (
            MethodSchema {
                name: "editor.viewport_pane_path",
                tool: "viewport_pane_path",
                description: "How the live viewport panes reach egui: `gpu` (the renderer's texture is \
                    registered as a native egui texture, no readback) or `cpu` (read back and uploaded \
                    each frame, the fallback). Without `path` it reports the setting.",
                params: &[ParamSchema {
                    name: "path",
                    kind: "string",
                    required: false,
                    description: "gpu or cpu.",
                }],
                result: "{ path, live }",
                mutating: true,
                permission: Permission::EditScene,
            },
            viewport_pane_path as Handler,
        ),
        (
            MethodSchema {
                name: "editor.view_asset",
                tool: "view_asset",
                description: "The asset viewer as a PNG plus details: a mesh (LOD, parts, materials, \
                    overlays: UV0/UV1 layout, normals, collision), a texture (mip, channel; \
                    `info.targets`: per enabled platform target the cooked format, size, mips, \
                    memory and disk bytes) or a WAV sound (waveform).",
                params: &[
                    ParamSchema {
                        name: "path",
                        kind: "string",
                        required: true,
                        description: "Project-relative path or builtin:cube/plane/sphere.",
                    },
                    P_WIDTH,
                    P_HEIGHT,
                    ParamSchema {
                        name: "lod",
                        kind: "number",
                        required: false,
                        description: "Mesh LOD (0 = full detail).",
                    },
                    ParamSchema {
                        name: "yaw",
                        kind: "number",
                        required: false,
                        description: "Mesh orbit yaw, radians.",
                    },
                    ParamSchema {
                        name: "pitch",
                        kind: "number",
                        required: false,
                        description: "Mesh orbit pitch, radians.",
                    },
                    ParamSchema {
                        name: "mip",
                        kind: "number",
                        required: false,
                        description: "Texture mip.",
                    },
                    ParamSchema {
                        name: "channel",
                        kind: "string",
                        required: false,
                        description: "Texture channel: rgba, r, g, b, a.",
                    },
                    ParamSchema {
                        name: "overlay",
                        kind: "string|array",
                        required: false,
                        description: "Mesh overlay (or a list): uv, uv1, normals, collision. Refusals: \
                            overlay_unknown, overlay_not_mesh, uv_set_missing, no_collision, \
                            collision_not_cooked (ADR-7469).",
                    },
                    ParamSchema {
                        name: "side_by_side",
                        kind: "boolean",
                        required: false,
                        description: "Mesh: every LOD left to right from the same camera, `width` split \
                            across the levels (no overlays); `info.lods` lists each level's triangles.",
                    },
                    ParamSchema {
                        name: "clip",
                        kind: "integer",
                        required: false,
                        description: "Animation: index of the clip to pose (default 0).",
                    },
                    ParamSchema {
                        name: "time",
                        kind: "number",
                        required: false,
                        description: "Animation: time in the clip in seconds, looping (default 0).",
                    },
                ],
                result: "{ path, width, height, mime, png_base64, info }",
                mutating: false,
                permission: Permission::Read,
            },
            view_asset as Handler,
        ),
        (
            MethodSchema {
                name: "editor.play_sound",
                tool: "play_sound",
                description: "Play a WAV through the editor's audio output (the offline mixer when there is no device).",
                params: &[ParamSchema {
                    name: "path",
                    kind: "string",
                    required: true,
                    description: "Project-relative path.",
                }],
                result: "{ path, seconds, queued }",
                mutating: false,
                permission: Permission::Read,
            },
            play_sound as Handler,
        ),
        (
            MethodSchema {
                name: "editor.thumbnails",
                tool: "thumbnails",
                description: "Batch thumbnails: many small square renders (models by path or entities in the \
                    open world) on one device with one warm renderer, grouped by size, each on the asset \
                    viewer's stage so identical jobs give identical pixels. A job picks its subject \
                    (`path` or `entity`), its look (`view` or `yaw`/`pitch`), its `size` and a `debug` mode. \
                    Failed jobs come back as blank pictures and count in `stats.failed`. After the first \
                    call `stats.pipelines_created` is 0.",
                params: &[
                    ParamSchema {
                        name: "jobs",
                        kind: "array",
                        required: true,
                        description: "Up to 256 jobs: { path | entity, view?: perspective|top|front|side, \
                            yaw?, pitch? (radians, win over view), size?, debug?: lit|wireframe }.",
                    },
                    ParamSchema {
                        name: "size",
                        kind: "number",
                        required: false,
                        description: "Default picture size in pixels for jobs without one (default 128, clamped to 16..=2048).",
                    },
                ],
                result: "{ images: [{ index, width, height, mime, png_base64 }], stats: { jobs, rendered, failed, \
                    sizes, cpu_ms, pipelines_created, bind_groups_created, textures_created, buffers_created } }",
                mutating: false,
                permission: Permission::Read,
            },
            thumbnails as Handler,
        ),
        (
            MethodSchema {
                name: "editor.spawn_gltf_hierarchy",
                tool: "spawn_gltf_hierarchy",
                description: "Spawn a glTF/GLB as a named entity hierarchy: one entity per scene node \
                    (Name, ChildOf, local Transform), meshes in node-local space with their materials, \
                    empty nodes and socket_* nodes as empty entities, skins as Skeleton + SkinnedMesh. \
                    collision_* nodes keep their entity (GltfCollisionNode) but are not drawn unless \
                    show_collision is set. KHR_lights_punctual nodes carry their light unless lights \
                    is false. Returns the root, every node (name, entity, parent, \
                    triangles, materials) and a report. Not undoable: delete the root to remove it.",
                params: &[
                    ParamSchema {
                        name: "path",
                        kind: "string",
                        required: true,
                        description: "Project-relative path of the .glb/.gltf.",
                    },
                    ParamSchema {
                        name: "editor_only",
                        kind: "boolean",
                        required: false,
                        description: "Tag every spawned entity GltfEditorOnly (skipped by saves and exports). Default false.",
                    },
                    ParamSchema {
                        name: "keep_sockets",
                        kind: "boolean",
                        required: false,
                        description: "Keep socket_* nodes as empty entities. Default true.",
                    },
                    ParamSchema {
                        name: "skins",
                        kind: "boolean",
                        required: false,
                        description: "Import skins (Skeleton + SkinnedMesh + bind-pose SkinJoints). Default true.",
                    },
                    ParamSchema {
                        name: "root_name",
                        kind: "string",
                        required: false,
                        description: "Name of the root entity (default: the file stem).",
                    },
                    ParamSchema {
                        name: "show_collision",
                        kind: "boolean",
                        required: false,
                        description: "Draw the meshes of collision_* nodes too (a debugging aid). Default false: collision hulls are hidden.",
                    },
                    ParamSchema {
                        name: "lights",
                        kind: "boolean",
                        required: false,
                        description: "Give KHR_lights_punctual nodes their PointLight, SpotLight or DirectionalLight. Default true.",
                    },
                ],
                result: "{ path, root, nodes: [{ name, gltf_index, entity, parent, triangles, materials, socket, collision, skin }], report, undoable }",
                mutating: true,
                permission: Permission::EditScene,
            },
            spawn_gltf_hierarchy as Handler,
        ),
        (
            MethodSchema {
                name: "editor.collision_layer",
                tool: "collision_layer",
                description: "Load a glTF/GLB with the keep_collision_nodes loader option and report its \
                    collision layer: the merged meshes of collision_* nodes (ADR-1658). Read-only; the \
                    drawn mesh is unchanged by the option. To see the hulls, spawn the model with \
                    editor.spawn_gltf_hierarchy { show_collision: true }.",
                params: &[ParamSchema {
                    name: "path",
                    kind: "string",
                    required: true,
                    description: "Project-relative path of the .glb/.gltf.",
                }],
                result: "{ path, has_collision, collision_triangles, collision_vertices, collision_bounds: { min, max } | null, render_triangles, undoable }",
                mutating: false,
                permission: Permission::Read,
            },
            collision_layer as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_override_round_trips_sort_order_and_rejects_non_integer() {
        let mut world = World::new();
        let entity = world.spawn_empty().id();
        let result = set_render_override(&mut world, &json!({"entity":entity.to_bits(), "sort_bias": -9}))
            .expect("sort override");
        assert_eq!(result["override"]["sort_bias"], -9);
        assert_eq!(result["override"]["blends"], false);
        for bad in [json!(1.5), json!(2147483648_i64), json!("1")] {
            assert!(
                set_render_override(&mut world, &json!({"entity":entity.to_bits(), "sort_bias":bad}))
                    .is_err()
            );
        }
        assert_eq!(
            world
                .get::<regia_render::RenderOverride>(entity)
                .expect("retained")
                .sort_bias,
            -9
        );
    }

    /// AST-21: `editor.view_asset` on a texture lists one `info.targets` row per platform
    /// target the manifest enables, each with a format and nonzero memory and disk sizes.
    #[test]
    fn view_asset_reports_one_target_row_per_enabled_platform() {
        let root = crate::texture_targets::test_project("view-asset-targets");
        let mut world = World::new();
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        let out = view_asset(
            &mut world,
            &json!({ "path": "assets/wall.png", "width": 64, "height": 48 }),
        )
        .expect("view_asset");
        let targets = out["info"]["targets"].as_array().cloned().unwrap_or_default();
        let platforms: Vec<&str> = targets.iter().filter_map(|t| t["platform"].as_str()).collect();
        assert_eq!(platforms.len(), 2, "{}", out["info"]);
        assert!(
            platforms.contains(&"linux") && platforms.contains(&"android"),
            "{platforms:?}"
        );
        for target in &targets {
            assert!(
                target["format"].as_str().is_some_and(|f| !f.is_empty()),
                "{target}"
            );
            assert!(target["memory_bytes"].as_u64().unwrap_or(0) > 0, "{target}");
            assert!(target["disk_bytes"].as_u64().unwrap_or(0) > 0, "{target}");
        }
        assert!(out["info"].get("targets_note").is_none(), "{}", out["info"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_capture_side_past_u32_is_the_default_not_the_largest() {
        let p = json!({ "width": 5_000_000_000_u64, "height": 100_000 });
        assert_eq!(dim(&p, "width", 320), 320, "an integer past u32: the default");
        assert_eq!(
            dim(&p, "height", 240),
            crate::screenshot::MAX_SIDE,
            "in u32: clamped"
        );
        assert_eq!(dim(&json!({ "width": 10 }), "width", 320), 64);
        assert_eq!(dim(&json!({}), "width", 320), 320);
    }

    /// `overlay` takes one name or a list, and its declared kind says
    /// so (a plain `string` kind would make a client send only one name).
    #[test]
    fn the_view_asset_overlay_param_is_declared_as_a_string_or_a_list() {
        let (schema, _) = methods()
            .into_iter()
            .find(|(m, _)| m.name == "editor.view_asset")
            .expect("registered");
        let overlay = schema
            .params
            .iter()
            .find(|p| p.name == "overlay")
            .expect("overlay param");
        let kinds: Vec<&str> = overlay.kind.split('|').collect();
        assert!(
            kinds.contains(&"string") && kinds.contains(&"array"),
            "{}",
            overlay.kind
        );
    }
}
