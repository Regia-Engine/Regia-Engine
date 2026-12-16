// SPDX-License-Identifier: MPL-2.0
//! The Terrain panel's brush sliders as one agent method (`editor.terrain_brush_set`, page
//! `book/agents/terrain-editing.md`).
//!
//! The Brush section of the Terrain panel (`terrain_panel::brush_controls`) edits the size, the
//! strength, the falloff and the falloff curve of the brush the next stroke uses. They had no agent
//! path (`terrain.stroke` takes its own brush arguments), so each was a `gap` row of the parity
//! allowlist. This module reads and writes the same [`TerrainTool`] fields the
//! sliders write. Everything is a plain function over the `World`, so tests drive it without a
//! display.
//!
//! The brush source (shape, image stamp or world-aligned pattern), the pen pressure response and
//! the Flatten options of the same section are fields of this method too (ADR-13638).

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_terrain::brush::BrushFalloff;
use regia_terrain::brush::erosion::{
    MAX_EROSION_ITERATIONS, MAX_HYDRAULIC_FACTOR, MAX_THERMAL_TALUS, MIN_HYDRAULIC_FACTOR,
};
use regia_terrain::brush::source::{
    BrushSourceKind, FlattenDirection, MAX_PATTERN_SCALE, MAX_TERRACE_STEP, MAX_TILING, MIN_PATTERN_SCALE,
    MaskChannel,
};
use regia_terrain::{BrushMode, BrushShape, BrushTarget, MAX_PAINT_DENSITY};
use serde_json::{Value, json};

use crate::terrain_tool::TerrainTool;
use crate::viewport_agent::Handler;

/// The largest brush size in meters, the reach `terrain.stroke` accepts.
pub const MAX_SIZE: f32 = 4096.0;

/// The falloff curves, in the order of the panel's "Falloff curve" slider.
const CURVES: [(&str, BrushFalloff); 4] = [
    ("smooth", BrushFalloff::Smooth),
    ("linear", BrushFalloff::Linear),
    ("sphere", BrushFalloff::Sphere),
    ("tip", BrushFalloff::Tip),
];

/// Which value the panel's Strength slider edits for the tool's current mode, and its range.
fn strength_kind(tool: &TerrainTool) -> (&'static str, f32, f32) {
    if tool.paint_mask {
        ("opacity", 0.0, 1.0)
    } else if tool.paint_density {
        ("density_target", 0.0, 1.0)
    } else if tool.paint_scatter {
        ("scatter_density", 0.001, MAX_PAINT_DENSITY)
    } else if matches!(
        tool.brush.mode,
        BrushMode::Raise { .. } | BrushMode::Lower { .. } | BrushMode::Noise { .. }
    ) {
        ("amount", 0.01, 1000.0)
    } else {
        ("opacity", 0.0, 1.0)
    }
}

/// The current strength value (see [`strength_kind`]).
fn strength(tool: &TerrainTool) -> f32 {
    if tool.paint_mask {
        return tool.brush.alpha;
    }
    if tool.paint_density {
        return tool.density_target;
    }
    if tool.paint_scatter {
        return tool.scatter_density;
    }
    match tool.brush.mode {
        BrushMode::Raise { amount } | BrushMode::Lower { amount } | BrushMode::Noise { amount, .. } => amount,
        _ => tool.brush.alpha,
    }
}

/// Current mode name reported by `editor.terrain_brush_set`.
fn mode_name(tool: &TerrainTool) -> &'static str {
    if tool.paint_mask {
        "mask"
    } else if tool.paint_density {
        "grass_density"
    } else if tool.paint_scatter {
        "scatter"
    } else if tool.cut_holes {
        "hole"
    } else if matches!(tool.brush.target, BrushTarget::LayerWeight { .. }) {
        "paint"
    } else {
        tool.brush.mode.name()
    }
}

/// Active erosion iteration count reported by `editor.terrain_brush_set`.
fn current_iterations(tool: &TerrainTool) -> u32 {
    match tool.brush.mode {
        BrushMode::ThermalErosion { iterations, .. } | BrushMode::HydraulicErosion { iterations, .. } => {
            iterations
        }
        _ => tool.thermal_iterations,
    }
}

/// The brush's state: `{ mode, shape, size, length, strength, strength_kind, falloff, curve,
/// source, image, channel, rotation, tiling, pattern_scale, pressure_size, pressure_strength,
/// pen_pressure, flatten_direction, flatten_slope, terrace_step, talus, iterations, rain,
/// sediment }`.
#[must_use]
pub fn state(world: &World) -> Value {
    let fresh;
    let tool = if let Some(tool) = world.get_resource::<TerrainTool>() {
        tool
    } else {
        fresh = TerrainTool::default();
        &fresh
    };
    let (shape, size, length) = match tool.brush.shape {
        BrushShape::Circle { radius } => ("circle", radius, None),
        BrushShape::Rectangle { width, length } => ("rectangle", width, Some(length)),
    };
    let (kind, _, _) = strength_kind(tool);
    let curve = CURVES
        .iter()
        .find(|(_, c)| *c == tool.brush.falloff)
        .map_or("smooth", |(name, _)| *name);
    let talus = match tool.brush.mode {
        BrushMode::ThermalErosion { talus, .. } => talus,
        _ => tool.thermal_talus,
    };
    let (rain, sediment) = match tool.brush.mode {
        BrushMode::HydraulicErosion { rain, sediment, .. } => (rain, sediment),
        _ => (tool.hydraulic_rain, tool.hydraulic_sediment),
    };
    json!({
        "mode": mode_name(tool),
        "shape": shape,
        "size": size,
        "length": length,
        "strength": strength(tool),
        "strength_kind": kind,
        "falloff": tool.brush.hardness,
        "curve": curve,
        "source": tool.source.kind.name(),
        "image": tool.source_image.as_ref().map(|p| p.to_string_lossy().into_owned()),
        "channel": tool.source_channel.name(),
        "rotation": tool.source.rotation_deg,
        "tiling": tool.source.tiling,
        "pattern_scale": tool.source.pattern_scale,
        "pressure_size": tool.pressure.size,
        "pressure_strength": tool.pressure.strength,
        "pen_pressure": tool.pen_pressure,
        "flatten_direction": tool.flatten.direction.name(),
        "flatten_slope": tool.flatten.slope,
        "terrace_step": tool.flatten.terrace_step,
        "talus": talus,
        "iterations": current_iterations(tool),
        "rain": rain,
        "sediment": sediment,
    })
}

fn refuse(reason: &str, message: String) -> RpcError {
    RpcError {
        code: INVALID_PARAMS,
        message,
        data: Some(json!({
            "code": "F0002",
            "reason": reason,
            "hint": "see book/agents/terrain-editing.md",
        })),
    }
}

/// A number parameter within `lo..=hi`, or the lowercase reason it was refused.
fn number(params: &Value, name: &str, reason: &str, lo: f32, hi: f32) -> Result<Option<f32>, RpcError> {
    let Some(value) = params.get(name) else {
        return Ok(None);
    };
    let n = value
        .as_f64()
        .map(|n| n as f32)
        .filter(|n| n.is_finite() && (lo..=hi).contains(n))
        .ok_or_else(|| refuse(reason, format!("`{name}` is a number from {lo} to {hi}")))?;
    Ok(Some(n))
}

/// A boolean parameter, or the lowercase reason it was refused.
fn flag(params: &Value, name: &str, reason: &str) -> Result<Option<bool>, RpcError> {
    params
        .get(name)
        .map(|v| {
            v.as_bool()
                .ok_or_else(|| refuse(reason, format!("`{name}` is true or false")))
        })
        .transpose()
}

/// A name parameter read by `from_name`, or the lowercase reason it was refused.
fn named<T>(
    params: &Value,
    name: &str,
    reason: &str,
    names: &str,
    from_name: impl Fn(&str) -> Option<T>,
) -> Result<Option<T>, RpcError> {
    params
        .get(name)
        .map(|v| {
            v.as_str()
                .and_then(&from_name)
                .ok_or_else(|| refuse(reason, format!("`{name}` is {names}")))
        })
        .transpose()
}

/// The brush source, pressure and Flatten fields of one call, validated and not yet written.
struct SourceEdits {
    kind: Option<BrushSourceKind>,
    /// `Some(None)` clears the image; `Some(Some(..))` is the path and the mask read from it.
    image: Option<Option<(std::path::PathBuf, regia_terrain::brush::source::StampMask)>>,
    channel: Option<MaskChannel>,
    rotation: Option<f32>,
    tiling: Option<f32>,
    pattern_scale: Option<f32>,
    pressure_size: Option<bool>,
    pressure_strength: Option<bool>,
    /// `Some(None)` clears the held pen pressure.
    pen_pressure: Option<Option<f32>>,
    flatten_direction: Option<FlattenDirection>,
    flatten_slope: Option<bool>,
    terrace_step: Option<f32>,
}

fn source_edits(world: &World, params: &Value) -> Result<SourceEdits, RpcError> {
    let kind = named(
        params,
        "source",
        "terrain_brush_bad_source",
        "shape, image or pattern",
        BrushSourceKind::from_name,
    )?;
    let channel = named(
        params,
        "channel",
        "terrain_brush_bad_channel",
        "luminance, red, green, blue or alpha",
        MaskChannel::from_name,
    )?;
    let (held_image, held_channel) = {
        let tool = world.resource::<TerrainTool>();
        (tool.source_image.clone(), tool.source_channel)
    };
    // A new image, or a new channel of the held one, is read now so a bad file refuses the call.
    let read_channel = channel.unwrap_or(held_channel);
    let image = match params.get("image") {
        None => match (channel, held_image) {
            (Some(c), Some(path)) if c != held_channel => Some(Some(read_mask(path, c)?)),
            _ => None,
        },
        Some(Value::Null) => Some(None),
        Some(Value::String(text)) => {
            let path = crate::agent_ext::document_request_path(world, "image", text)?;
            Some(Some(read_mask(path, read_channel)?))
        }
        Some(_) => {
            return Err(refuse(
                "terrain_brush_bad_image",
                "`image` is a path to an image file, or null to clear it".into(),
            ));
        }
    };
    let pen_pressure = match params.get("pen_pressure") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(_) => Some(number(
            params,
            "pen_pressure",
            "terrain_brush_bad_pen_pressure",
            0.0,
            1.0,
        )?),
    };
    Ok(SourceEdits {
        kind,
        image,
        channel,
        rotation: number(params, "rotation", "terrain_brush_bad_rotation", -360.0, 360.0)?,
        tiling: number(params, "tiling", "terrain_brush_bad_tiling", 1.0, MAX_TILING)?,
        pattern_scale: number(
            params,
            "pattern_scale",
            "terrain_brush_bad_pattern_scale",
            MIN_PATTERN_SCALE,
            MAX_PATTERN_SCALE,
        )?,
        pressure_size: flag(params, "pressure_size", "terrain_brush_bad_pressure")?,
        pressure_strength: flag(params, "pressure_strength", "terrain_brush_bad_pressure")?,
        pen_pressure,
        flatten_direction: named(
            params,
            "flatten_direction",
            "terrain_brush_bad_flatten_direction",
            "both, raise_only or lower_only",
            FlattenDirection::from_name,
        )?,
        flatten_slope: flag(params, "flatten_slope", "terrain_brush_bad_flatten_slope")?,
        terrace_step: number(
            params,
            "terrace_step",
            "terrain_brush_bad_terrace_step",
            0.0,
            MAX_TERRACE_STEP,
        )?,
    })
}

fn read_mask(
    path: std::path::PathBuf,
    channel: MaskChannel,
) -> Result<(std::path::PathBuf, regia_terrain::brush::source::StampMask), RpcError> {
    let mask = crate::terrain_tool::load_stamp_mask(&path, channel)
        .map_err(|e| refuse("terrain_brush_bad_image", format!("`image` cannot be read: {e}")))?;
    Ok((path, mask))
}

fn apply_source_edits(tool: &mut TerrainTool, edits: SourceEdits) {
    if let Some(kind) = edits.kind {
        tool.source.kind = kind;
    }
    if let Some(c) = edits.channel {
        tool.source_channel = c;
    }
    match edits.image {
        Some(Some((path, mask))) => {
            tool.source.mask = Some(mask);
            tool.source_image = Some(path);
        }
        Some(None) => tool.clear_source_image(),
        None => {}
    }
    if let Some(v) = edits.rotation {
        tool.source.rotation_deg = v;
    }
    if let Some(v) = edits.tiling {
        tool.source.tiling = v;
    }
    if let Some(v) = edits.pattern_scale {
        tool.source.pattern_scale = v;
    }
    if let Some(v) = edits.pressure_size {
        tool.pressure.size = v;
    }
    if let Some(v) = edits.pressure_strength {
        tool.pressure.strength = v;
    }
    if let Some(v) = edits.pen_pressure {
        tool.set_pen_pressure(v);
    }
    if let Some(v) = edits.flatten_direction {
        tool.flatten.direction = v;
    }
    if let Some(v) = edits.flatten_slope {
        tool.flatten.slope = v;
    }
    if let Some(v) = edits.terrace_step {
        tool.flatten.terrace_step = v;
    }
}

/// Parses an optional brush mode name for `editor.terrain_brush_set`.
fn parse_mode(params: &Value) -> Result<Option<&'static str>, RpcError> {
    let Some(val) = params.get("mode") else {
        return Ok(None);
    };
    let s = val.as_str().ok_or_else(|| {
        refuse(
            "terrain_brush_bad_mode",
            "`mode` must be raise, lower, flatten, assign, smooth, noise, ramp, paint, thermal_erosion, hydraulic_erosion or mask".into(),
        )
    })?;
    let canonical = match s {
        "raise" => "raise",
        "lower" => "lower",
        "flatten" => "flatten",
        "assign" => "assign",
        "smooth" => "smooth",
        "noise" => "noise",
        "ramp" => "ramp",
        "paint" => "paint",
        "thermal_erosion" => "thermal_erosion",
        "hydraulic_erosion" => "hydraulic_erosion",
        "mask" => "mask",
        _ => {
            return Err(refuse(
                "terrain_brush_bad_mode",
                format!(
                    "unknown mode `{s}`: raise, lower, flatten, assign, smooth, noise, ramp, paint, thermal_erosion, hydraulic_erosion or mask"
                ),
            ));
        }
    };
    Ok(Some(canonical))
}

fn strength_range_for_mode(tool: &TerrainTool, requested_mode: Option<&str>) -> (f32, f32) {
    match requested_mode {
        Some("raise" | "lower" | "noise") => (0.01, 1000.0),
        Some(_) => (0.0, 1.0),
        None => {
            let (_, lo, hi) = strength_kind(tool);
            (lo, hi)
        }
    }
}

fn apply_mode(tool: &mut TerrainTool, mode: &str) {
    match mode {
        "raise" => tool.select_mode(1),
        "lower" => tool.select_mode(2),
        "flatten" => tool.select_mode(3),
        "smooth" => tool.select_mode(4),
        "paint" => tool.select_mode(5),
        "noise" => tool.select_mode(6),
        "ramp" => tool.select_mode(7),
        "assign" => {
            tool.cut_holes = false;
            tool.paint_scatter = false;
            tool.paint_density = false;
            tool.paint_mask = false;
            tool.brush.mode = BrushMode::Assign { value: 0.0 };
            tool.brush.target = BrushTarget::Height;
        }
        "thermal_erosion" => tool.select_thermal_erosion(),
        "hydraulic_erosion" => tool.select_hydraulic_erosion(),
        "mask" => tool.select_mask_mode(),
        _ => {}
    }
}

fn handler(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    // Validate every parameter before any write: a refused call leaves the brush as it was.
    world.init_resource::<TerrainTool>();
    let requested_mode = parse_mode(params)?;
    let (lo, hi, circle) = {
        let tool = world.resource::<TerrainTool>();
        let (lo, hi) = strength_range_for_mode(tool, requested_mode);
        (lo, hi, matches!(tool.brush.shape, BrushShape::Circle { .. }))
    };
    let size = number(params, "size", "terrain_brush_bad_size", 0.01, MAX_SIZE)?;
    let length = number(params, "length", "terrain_brush_bad_length", 0.01, MAX_SIZE)?;
    let new_strength = number(params, "strength", "terrain_brush_bad_strength", lo, hi)?;
    let falloff = number(params, "falloff", "terrain_brush_bad_falloff", 0.0, 1.0)?;
    let talus = number(params, "talus", "terrain_brush_bad_talus", 0.0, MAX_THERMAL_TALUS)?;
    let iterations = params
        .get("iterations")
        .map(|v| {
            v.as_u64()
                .filter(|&n| (1..=u64::from(MAX_EROSION_ITERATIONS)).contains(&n))
                .map(|n| n as u32)
                .ok_or_else(|| {
                    refuse(
                        "terrain_brush_bad_iterations",
                        format!("`iterations` is an integer from 1 to {MAX_EROSION_ITERATIONS}"),
                    )
                })
        })
        .transpose()?;
    let rain = number(
        params,
        "rain",
        "terrain_brush_bad_rain",
        MIN_HYDRAULIC_FACTOR,
        MAX_HYDRAULIC_FACTOR,
    )?;
    let sediment = number(
        params,
        "sediment",
        "terrain_brush_bad_sediment",
        MIN_HYDRAULIC_FACTOR,
        MAX_HYDRAULIC_FACTOR,
    )?;
    let curve = params
        .get("curve")
        .map(|v| {
            v.as_str()
                .and_then(|s| CURVES.iter().find(|(name, _)| *name == s))
                .map(|(_, c)| *c)
                .ok_or_else(|| {
                    refuse(
                        "terrain_brush_bad_curve",
                        "`curve` is smooth, linear, sphere or tip".into(),
                    )
                })
        })
        .transpose()?;
    if length.is_some() && circle {
        return Err(refuse(
            "terrain_brush_no_length",
            "a circle brush has no `length`: only a rectangle brush does".into(),
        ));
    }
    let edits = source_edits(world, params)?;
    let mut tool = world.resource_mut::<TerrainTool>();
    if let Some(mode) = requested_mode {
        apply_mode(&mut tool, mode);
    }
    if let Some(v) = talus {
        tool.thermal_talus = v;
        if let BrushMode::ThermalErosion { talus: t, .. } = &mut tool.brush.mode {
            *t = v;
        }
    }
    if let Some(n) = iterations {
        match &mut tool.brush.mode {
            BrushMode::ThermalErosion { iterations: it, .. } => {
                *it = n;
                tool.thermal_iterations = n;
            }
            BrushMode::HydraulicErosion { iterations: it, .. } => {
                *it = n;
                tool.hydraulic_iterations = n;
            }
            _ => {
                tool.thermal_iterations = n;
                tool.hydraulic_iterations = n;
            }
        }
    }
    if let Some(v) = rain {
        tool.hydraulic_rain = v;
        if let BrushMode::HydraulicErosion { rain: r, .. } = &mut tool.brush.mode {
            *r = v;
        }
    }
    if let Some(v) = sediment {
        tool.hydraulic_sediment = v;
        if let BrushMode::HydraulicErosion { sediment: s, .. } = &mut tool.brush.mode {
            *s = v;
        }
    }
    apply_source_edits(&mut tool, edits);
    match &mut tool.brush.shape {
        BrushShape::Circle { radius } => {
            if let Some(s) = size {
                *radius = s;
            }
        }
        BrushShape::Rectangle { width, length: l } => {
            if let Some(s) = size {
                *width = s;
            }
            if let Some(v) = length {
                *l = v;
            }
        }
    }
    if let Some(v) = new_strength {
        if tool.paint_mask {
            tool.brush.alpha = v;
        } else if tool.paint_density {
            tool.density_target = v;
        } else if tool.paint_scatter {
            tool.scatter_density = v;
        } else {
            match &mut tool.brush.mode {
                BrushMode::Raise { amount }
                | BrushMode::Lower { amount }
                | BrushMode::Noise { amount, .. } => *amount = v,
                _ => tool.brush.alpha = v,
            }
        }
    }
    if let Some(v) = falloff {
        tool.brush.hardness = v;
    }
    if let Some(c) = curve {
        tool.brush.falloff = c;
    }
    Ok(state(world))
}

/// The agent method of the brush sliders.
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.terrain_brush_set",
            tool: "terrain_brush_set",
            description: "The Terrain panel's Brush section: reads the brush the next stroke uses and optionally \
                sets its size, strength, falloff and falloff curve, the brush source (an image stamp or a \
                world-aligned pattern), the pen pressure response and the Flatten options, as the panel does.",
            params: &[
                ParamSchema {
                    name: "mode",
                    kind: "string",
                    required: false,
                    description: "Sculpt or paint mode: raise, lower, flatten, assign, smooth, noise, ramp, \
                        paint, thermal_erosion, hydraulic_erosion or mask.",
                },
                ParamSchema {
                    name: "size",
                    kind: "number",
                    required: false,
                    description: "Circle radius or rectangle width in meters, 0.01 to 4096.",
                },
                ParamSchema {
                    name: "length",
                    kind: "number",
                    required: false,
                    description: "Rectangle length in meters, 0.01 to 4096 (refused for a circle brush).",
                },
                ParamSchema {
                    name: "strength",
                    kind: "number",
                    required: false,
                    description: "What the Strength slider edits for the current mode (`strength_kind`): \
                        an amount in meters, an opacity or a grass density target from 0 to 1, or a scatter density.",
                },
                ParamSchema {
                    name: "falloff",
                    kind: "number",
                    required: false,
                    description: "Hardness, 0 fades from the center and 1 keeps full strength to the edge.",
                },
                ParamSchema {
                    name: "curve",
                    kind: "string",
                    required: false,
                    description: "Falloff curve: smooth, linear, sphere or tip.",
                },
                ParamSchema {
                    name: "source",
                    kind: "string",
                    required: false,
                    description: "Brush source: shape (the plain shape), image (a stamp that follows the brush) \
                        or pattern (a tiling image fixed to world space). Needs an `image` to mask the stroke.",
                },
                ParamSchema {
                    name: "image",
                    kind: "string|null",
                    required: false,
                    description: "Image file read as the source mask (downscaled to 1024 texels), under the \
                        project or the temp directory; null clears it.",
                },
                ParamSchema {
                    name: "channel",
                    kind: "string",
                    required: false,
                    description: "Image channel read as the mask: luminance, red, green, blue or alpha.",
                },
                ParamSchema {
                    name: "rotation",
                    kind: "number",
                    required: false,
                    description: "Mask rotation in degrees, -360 to 360.",
                },
                ParamSchema {
                    name: "tiling",
                    kind: "number",
                    required: false,
                    description: "Image stamp repeats across the brush, 1 to 16.",
                },
                ParamSchema {
                    name: "pattern_scale",
                    kind: "number",
                    required: false,
                    description: "Meters one pattern repeat covers, 0.01 to 65536.",
                },
                ParamSchema {
                    name: "pressure_size",
                    kind: "boolean",
                    required: false,
                    description: "Pen pressure scales the brush size.",
                },
                ParamSchema {
                    name: "pressure_strength",
                    kind: "boolean",
                    required: false,
                    description: "Pen pressure scales the brush strength.",
                },
                ParamSchema {
                    name: "pen_pressure",
                    kind: "number|null",
                    required: false,
                    description: "The pen pressure the next stroke uses, 0 to 1, as a tablet reports it; null \
                        means no pen (full size and strength).",
                },
                ParamSchema {
                    name: "flatten_direction",
                    kind: "string",
                    required: false,
                    description: "Flatten moves samples both ways, raise_only or lower_only.",
                },
                ParamSchema {
                    name: "flatten_slope",
                    kind: "boolean",
                    required: false,
                    description: "Flatten to the slope under the stroke start instead of a level plane.",
                },
                ParamSchema {
                    name: "terrace_step",
                    kind: "number",
                    required: false,
                    description: "Flatten in terraces this many meters apart, 0 (off) to 10000.",
                },
                ParamSchema {
                    name: "talus",
                    kind: "number",
                    required: false,
                    description: "Thermal erosion talus threshold in meters per cell, 0 to 100.",
                },
                ParamSchema {
                    name: "iterations",
                    kind: "integer",
                    required: false,
                    description: "Thermal or hydraulic erosion passes per stroke, 1 to 64.",
                },
                ParamSchema {
                    name: "rain",
                    kind: "number",
                    required: false,
                    description: "Hydraulic erosion rain intensity multiplier, 0.01 to 10.",
                },
                ParamSchema {
                    name: "sediment",
                    kind: "number",
                    required: false,
                    description: "Hydraulic erosion sediment carrying capacity multiplier, 0.01 to 10.",
                },
            ],
            result: "{ mode, shape, size, length, strength, strength_kind, falloff, curve, source, image, \
                channel, rotation, tiling, pattern_scale, pressure_size, pressure_strength, pen_pressure, \
                flatten_direction, flatten_slope, terrace_step, talus, iterations, rain, sediment }",
            mutating: true,
            permission: Permission::EditScene,
        },
        handler as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_defaults_read_back_and_a_set_writes_the_slider_fields() {
        let mut world = World::new();
        let read = state(&world);
        assert_eq!(read["shape"], "circle");
        assert_eq!(read["strength_kind"], "amount");
        let out = handler(
            &mut world,
            &json!({ "size": 20.0, "strength": 2.0, "falloff": 0.25, "curve": "sphere" }),
        )
        .expect("set");
        assert_eq!(out["size"], json!(20.0));
        let tool = world.resource::<TerrainTool>();
        assert_eq!(tool.brush.shape, BrushShape::Circle { radius: 20.0 });
        assert_eq!(tool.brush.hardness, 0.25);
        assert_eq!(tool.brush.falloff, BrushFalloff::Sphere);
        assert!(matches!(tool.brush.mode, BrushMode::Raise { amount } if amount == 2.0));
    }

    #[test]
    fn strength_follows_the_mode_like_the_slider() {
        let mut world = World::new();
        world.init_resource::<TerrainTool>();
        world.resource_mut::<TerrainTool>().select_mode(0);
        assert_eq!(state(&world)["strength_kind"], "density_target");
        handler(&mut world, &json!({ "strength": 0.5 })).expect("grass");
        assert_eq!(world.resource::<TerrainTool>().density_target, 0.5);
        world.resource_mut::<TerrainTool>().select_mode(9);
        assert_eq!(state(&world)["strength_kind"], "scatter_density");
        handler(&mut world, &json!({ "strength": 1.5 })).expect("scatter");
        assert_eq!(world.resource::<TerrainTool>().scatter_density, 1.5);
        world.resource_mut::<TerrainTool>().select_mode(3);
        assert_eq!(state(&world)["strength_kind"], "opacity");
        handler(&mut world, &json!({ "strength": 0.75 })).expect("flatten");
        assert_eq!(world.resource::<TerrainTool>().brush.alpha, 0.75);
        // An opacity above 1 is refused, as the slider's range does.
        let err = handler(&mut world, &json!({ "strength": 3.0 })).expect_err("range");
        assert_eq!(
            err.data.as_ref().and_then(|d| d["reason"].as_str()),
            Some("terrain_brush_bad_strength")
        );
    }

    #[test]
    fn a_rectangle_takes_width_and_length_and_a_circle_refuses_length() {
        let mut world = World::new();
        world.init_resource::<TerrainTool>();
        world.resource_mut::<TerrainTool>().brush.shape = BrushShape::Rectangle {
            width: 4.0,
            length: 6.0,
        };
        let out = handler(&mut world, &json!({ "size": 10.0, "length": 30.0 })).expect("rect");
        assert_eq!(out["shape"], "rectangle");
        assert_eq!(out["size"], json!(10.0));
        assert_eq!(out["length"], json!(30.0));
        world.resource_mut::<TerrainTool>().brush.shape = BrushShape::Circle { radius: 8.0 };
        let before = state(&world);
        let err = handler(&mut world, &json!({ "size": 50.0, "length": 3.0 })).expect_err("circle");
        assert_eq!(
            err.data.as_ref().and_then(|d| d["reason"].as_str()),
            Some("terrain_brush_no_length")
        );
        assert_eq!(state(&world), before, "a refused call changes nothing");
    }

    #[test]
    fn bad_values_are_refused_before_anything_is_written() {
        let mut world = World::new();
        let before = state(&world);
        for (params, reason) in [
            (json!({ "size": 0.0 }), "terrain_brush_bad_size"),
            (json!({ "size": 5000.0 }), "terrain_brush_bad_size"),
            (json!({ "size": "big" }), "terrain_brush_bad_size"),
            (
                json!({ "falloff": 1.5, "size": 3.0 }),
                "terrain_brush_bad_falloff",
            ),
            (json!({ "curve": "wavy", "size": 3.0 }), "terrain_brush_bad_curve"),
            (json!({ "strength": -1.0 }), "terrain_brush_bad_strength"),
        ] {
            let err = handler(&mut world, &params).expect_err("refused");
            assert_eq!(err.data.as_ref().and_then(|d| d["reason"].as_str()), Some(reason));
            assert_eq!(state(&world), before, "{params}");
        }
    }

    /// WLD-04 / WLD-09: the brush source, pen pressure and Flatten options read back and write
    /// the fields the panel writes; a bad image or value refuses the whole call.
    #[test]
    fn wld04_wld09_source_pressure_and_flatten_fields_read_and_write() {
        let mut extension = regia_agent::extension::AgentExtension::default();
        for (schema, handler) in methods() {
            extension.register(schema, handler);
        }
        let (_, handler) = extension
            .method("editor.terrain_brush_set")
            .expect("registered method");
        let dir = regia_test_utils::unique_temp_dir("terrain-brush-set-source");
        let mut world = World::new();
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(dir.clone()),
        });
        // Red bright on the left texel, green bright on the right one.
        let png = dir.join("stamp.png");
        image::RgbaImage::from_raw(2, 1, vec![255, 0, 0, 255, 0, 255, 0, 255])
            .expect("pixels")
            .save(&png)
            .expect("png");
        let read = state(&world);
        assert_eq!(read["source"], "shape");
        assert_eq!(read["image"], Value::Null);
        assert_eq!(read["pen_pressure"], Value::Null);
        assert_eq!(read["flatten_direction"], "both");

        let out = handler(
            &mut world,
            &json!({
                "source": "image", "image": "stamp.png", "channel": "red", "rotation": 90.0,
                "tiling": 2.0, "pattern_scale": 16.0, "pressure_size": true, "pen_pressure": 0.4,
                "flatten_direction": "raise_only", "flatten_slope": true, "terrace_step": 0.5,
            }),
        )
        .expect("set");
        assert_eq!(out["source"], "image");
        assert_eq!(out["channel"], "red");
        assert_eq!(out["rotation"], json!(90.0));
        assert_eq!(out["tiling"], json!(2.0));
        assert_eq!(out["pattern_scale"], json!(16.0));
        assert_eq!(out["pressure_size"], true);
        assert_eq!(out["pressure_strength"], false);
        assert_eq!(out["flatten_direction"], "raise_only");
        assert_eq!(out["flatten_slope"], true);
        assert_eq!(out["terrace_step"], json!(0.5));
        assert!(
            out["image"].as_str().is_some_and(|p| p.ends_with("stamp.png")),
            "{out}"
        );
        {
            let tool = world.resource::<TerrainTool>();
            assert!(tool.source.is_masked());
            let mask = tool.source.mask.as_ref().expect("mask");
            assert_eq!(mask.size(), (2, 1));
            assert_eq!(tool.pen_pressure, Some(0.4));
            assert!(tool.flatten.is_active());
        }
        let red_left = |world: &World| {
            let mask = world.resource::<TerrainTool>().source.mask.clone().expect("mask");
            mask.sample(regia_core::math::Vec2::new(0.25, 0.5), false)
        };
        assert!((red_left(&world) - 1.0).abs() < 1e-4);
        // A new channel re-reads the held image.
        handler(&mut world, &json!({ "channel": "green" })).expect("channel");
        assert!(red_left(&world) < 1e-4, "green is dark on the left texel");

        // Refusals change nothing, the image included.
        let before = state(&world);
        for (params, reason) in [
            (
                json!({ "source": "brush", "size": 3.0 }),
                "terrain_brush_bad_source",
            ),
            (
                json!({ "image": "missing.png", "size": 3.0 }),
                "terrain_brush_bad_image",
            ),
            (json!({ "image": 5, "size": 3.0 }), "terrain_brush_bad_image"),
            (json!({ "channel": "cyan" }), "terrain_brush_bad_channel"),
            (json!({ "tiling": 0.5 }), "terrain_brush_bad_tiling"),
            (json!({ "pattern_scale": 0.0 }), "terrain_brush_bad_pattern_scale"),
            (json!({ "rotation": 720.0 }), "terrain_brush_bad_rotation"),
            (json!({ "pressure_size": "yes" }), "terrain_brush_bad_pressure"),
            (json!({ "pen_pressure": 1.5 }), "terrain_brush_bad_pen_pressure"),
            (
                json!({ "flatten_direction": "up" }),
                "terrain_brush_bad_flatten_direction",
            ),
            (json!({ "flatten_slope": 1 }), "terrain_brush_bad_flatten_slope"),
            (json!({ "terrace_step": -1.0 }), "terrain_brush_bad_terrace_step"),
        ] {
            let err = handler(&mut world, &params).expect_err("refused");
            assert_eq!(
                err.data.as_ref().and_then(|d| d["reason"].as_str()),
                Some(reason),
                "{params}"
            );
            assert_eq!(state(&world), before, "{params}");
        }
        let err = handler(&mut world, &json!({ "image": "/etc/hostname" })).expect_err("outside");
        assert_eq!(err.code, INVALID_PARAMS);
        assert_eq!(state(&world), before);

        // Null clears the image and the pen.
        let out = handler(&mut world, &json!({ "image": null, "pen_pressure": null })).expect("clear");
        assert_eq!(out["image"], Value::Null);
        assert_eq!(out["pen_pressure"], Value::Null);
        assert!(!world.resource::<TerrainTool>().source.is_masked());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
