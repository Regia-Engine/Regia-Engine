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

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_terrain::brush::BrushFalloff;
use regia_terrain::{BrushMode, BrushShape, MAX_PAINT_DENSITY};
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
    if tool.paint_density {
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

/// The brush's state: `{ shape, size, length, strength, strength_kind, falloff, curve }`.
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
    json!({
        "shape": shape,
        "size": size,
        "length": length,
        "strength": strength(tool),
        "strength_kind": kind,
        "falloff": tool.brush.hardness,
        "curve": curve,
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

fn handler(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    // Validate every parameter before any write: a refused call leaves the brush as it was.
    world.init_resource::<TerrainTool>();
    let (lo, hi, circle) = {
        let tool = world.resource::<TerrainTool>();
        let (_, lo, hi) = strength_kind(tool);
        (lo, hi, matches!(tool.brush.shape, BrushShape::Circle { .. }))
    };
    let size = number(params, "size", "terrain_brush_bad_size", 0.01, MAX_SIZE)?;
    let length = number(params, "length", "terrain_brush_bad_length", 0.01, MAX_SIZE)?;
    let new_strength = number(params, "strength", "terrain_brush_bad_strength", lo, hi)?;
    let falloff = number(params, "falloff", "terrain_brush_bad_falloff", 0.0, 1.0)?;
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
    let mut tool = world.resource_mut::<TerrainTool>();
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
        if tool.paint_density {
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
                sets its size, strength, falloff and falloff curve, as the sliders do.",
            params: &[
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
            ],
            result: "{ shape, size, length, strength, strength_kind, falloff, curve }",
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
}
