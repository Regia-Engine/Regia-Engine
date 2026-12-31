// SPDX-License-Identifier: MPL-2.0
//! The JSON Schema shapes of structured params, which `agent.schema` shows in place of a bare type.
//! The `render.out_start` ones (ADR-1572) take every enum and limit from the constant or enum the
//! parser reads, so a new bus, AOV, ease or format shows up here without an edit.

use regia_audio::{BusLayout, MAX_MIXDOWN_STEMS, MIXDOWN_SAMPLE_RATES};
use serde_json::{Value, json};

use crate::render_out_values::{
    Aov, DEFAULT_SAMPLE_RATE, Ease, MAX_CUTS, MAX_KEY_SCALE, MAX_TIME_KEYS, SampleFormat, Timeline,
};

/// The bus names `audio.stems` can name in a default bus layout: the mixer buses (including
/// `Master`) and the send buses (`Reverb`), in layout order. A project's `config/audio.ron` may
/// define others; the mixer checks every stem against the layout it runs.
#[doc(hidden)]
pub fn stem_bus_names() -> Vec<String> {
    let layout = BusLayout::default_tree();
    layout
        .buses
        .iter()
        .map(|bus| bus.name.clone())
        .chain(layout.send_buses.iter().map(|bus| bus.name.clone()))
        .collect()
}

fn audio_shape() -> Value {
    json!({
        "type": ["boolean", "object"],
        "properties": {
            "sample_rate": {
                "type": "integer",
                "minimum": MIXDOWN_SAMPLE_RATES.start(),
                "maximum": MIXDOWN_SAMPLE_RATES.end(),
                "default": DEFAULT_SAMPLE_RATE,
                "description": "Mixdown sample rate, Hz.",
            },
            "format": {
                "type": "string",
                "enum": SampleFormat::ALL.map(SampleFormat::name),
                "default": SampleFormat::Pcm24.name(),
                "description": "How each sample is stored.",
            },
            "stems": {
                "type": "array",
                "maxItems": MAX_MIXDOWN_STEMS,
                "uniqueItems": true,
                "items": { "type": "string", "enum": stem_bus_names() },
                "description": "Buses also written to their own WAV (<name>_audio_<bus>.wav, after the bus fader). The enum lists the default layout; a project's config/audio.ron may define more buses.",
            },
            "timeline": {
                "type": "string",
                "enum": Timeline::ALL.map(Timeline::name),
                "default": Timeline::Render.name(),
                "description": "Which clock the WAV follows: render (sounds keep speed and pitch under a time_map), output (the simulation clock resampled to the video's length) or sim (the simulation clock unresampled).",
            },
        },
        "additionalProperties": false,
    })
}

#[doc(hidden)]
pub fn aovs_shape() -> Value {
    json!({
        "type": "array",
        "items": { "type": "string", "enum": Aov::ALL.map(Aov::name) },
        "uniqueItems": true,
    })
}

fn time_map_shape() -> Value {
    json!({
        "type": "array",
        "maxItems": MAX_TIME_KEYS,
        "items": {
            "type": "object",
            "properties": {
                "frame": { "type": "integer", "minimum": 0, "description": "Delivered frame the key sits on." },
                "scale": {
                    "type": "number",
                    "minimum": 0,
                    "maximum": MAX_KEY_SCALE,
                    "description": "Simulation time per unit of video time (1 = real time).",
                },
                "ease": {
                    "type": "string",
                    "enum": Ease::ALL.map(Ease::name),
                    "default": Ease::Smooth.name(),
                    "description": "How the scale ramps into this key from the key before it.",
                },
            },
            "required": ["frame", "scale"],
            "additionalProperties": false,
        },
    })
}

fn cuts_shape() -> Value {
    json!({
        "type": "array",
        "maxItems": MAX_CUTS,
        "items": { "type": "integer", "minimum": 0 },
    })
}

/// The structured schema of `render.out_start`'s param `name`, if it has one beyond its plain type.
/// The caller adds the description.
#[doc(hidden)]
pub fn render_out(name: &str) -> Option<Value> {
    match name {
        "audio" => Some(audio_shape()),
        "aovs" => Some(aovs_shape()),
        "time_map" => Some(time_map_shape()),
        "cuts" => Some(cuts_shape()),
        _ => None,
    }
}

/// Structured parameter schemas for discovery and the protocol snapshot.
#[doc(hidden)]
pub fn collision_decompose(name: &str) -> Option<Value> {
    let p = regia_physics::convex_decomposition::collision_aware::Params::default();
    let integer = |min: u32, max: u32, default: u32| json!({"type":"integer","minimum":min,"maximum":max,"default":default});
    match name {
        "mesh" => Some(json!({
            "type":"object", "additionalProperties":false, "required":["vertices","triangles"],
            "properties": {
                "vertices":{"type":"array","maxItems":100000,"items":{"type":"array","minItems":3,"maxItems":3,"items":{"type":"number"}}},
                "triangles":{"type":"array","maxItems":200000,"items":{"type":"array","minItems":3,"maxItems":3,"items":{"type":"integer","minimum":0,"maximum":u32::MAX}}}
            }
        })),
        "params" => Some(json!({
            "type":"object", "additionalProperties":false,
            "properties": {
                "threshold":{"type":"number","exclusiveMinimum":0.0,"maximum":1.0,"default":p.threshold},
                "max_hulls":integer(1,64,p.max_hulls),
                "resolution":integer(32,16384,p.resolution),
                "seed":{"type":"integer","minimum":0,"maximum":u64::MAX,"default":p.seed},
                "mcts_iterations":integer(1,512,p.mcts_iterations),
                "mcts_nodes":integer(1,16,p.mcts_nodes),
                "mcts_depth":integer(1,6,p.mcts_depth),
                "max_depth":integer(1,16,p.max_depth),
                "merge":{"type":"boolean","default":p.merge}
            }
        })),
        _ => None,
    }
}

/// Nested vertex-cache schema without linking the desktop pipeline.
#[doc(hidden)]
pub fn skin_decompose(param: &str) -> Option<Value> {
    match param {
        "clip" => {
            let point = json!({ "type": "array", "minItems": 3, "maxItems": 3,
                "items": { "type": "number", "minimum": -1e15, "maximum": 1e15 } });
            let positions = json!({ "type": "array", "minItems": 3, "items": point });
            Some(json!({ "type": "object", "additionalProperties": false,
                "required": ["rest_positions", "frames"], "properties": {
                    "rest_positions": positions,
                    "frames": { "type": "array", "minItems": 1, "items": positions }
                } }))
        }
        "bone_count" => Some(json!({ "type": "integer", "minimum": 1, "maximum": 64 })),
        "iterations" => Some(json!({ "type": "integer", "minimum": 1, "maximum": 1000, "default": 30 })),
        "max_influences" => Some(json!({ "type": "integer", "minimum": 1, "maximum": 8, "default": 4 })),
        _ => None,
    }
}

#[doc(hidden)]
pub fn sculpt(param: &str) -> Option<Value> {
    let vector = json!({"type":"array", "items":{"type":"number", "minimum":-1000000, "maximum":1000000}, "minItems":3, "maxItems":3});
    match param {
        "sample" => Some(json!({"type":"object", "additionalProperties":false,
            "required":["center","normal","pressure","delta","world_per_pixel"],
            "properties":{"center":vector, "normal":vector, "delta":vector,
                "pressure":{"type":"number","minimum":0,"maximum":1},
                "world_per_pixel":{"type":"number","minimum":1e-9,"maximum":100000}}})),
        "brush" => Some(json!({"type":"object", "additionalProperties":false,
            "properties":{"kind":{"enum":["draw","clay_strips","inflate","smooth","flatten","pinch","crease","grab","snake_hook","mask"]},
                "radius":{"type":"number","minimum":1e-5,"maximum":100000},
                "strength":{"type":"number","minimum":-1,"maximum":1},
                "falloff":{"enum":["smooth","linear","sharp","constant"]},
                "spacing":{"oneOf":[{"const":0},{"type":"number","minimum":0.001,"maximum":2}]},
                "symmetry":{"type":"object","additionalProperties":false,"properties":{"x":{"type":"boolean"},"y":{"type":"boolean"},"z":{"type":"boolean"}}},
                "detail":{"oneOf":[{"type":"null"},
                    {"type":"object","additionalProperties":false,"required":["world"],"properties":{"world":{"type":"number","minimum":1e-5,"maximum":100000}}},
                    {"type":"object","additionalProperties":false,"required":["screen"],"properties":{"screen":{"type":"number","minimum":1e-5,"maximum":100000}}}]}}})),
        "sphere" => Some(
            json!({"type":"object","additionalProperties":false,"required":["longitude","latitude","radius"],
            "properties":{"longitude":{"type":"integer","minimum":3,"maximum":1000000},"latitude":{"type":"integer","minimum":2,"maximum":1000000},"radius":{"type":"number","exclusiveMinimum":0,"maximum":100000}}}),
        ),
        "mesh" => Some(
            json!({"type":"object","additionalProperties":false,"required":["positions","triangles"],
            "properties":{"positions":{"type":"array","maxItems":1000000,"items":vector},
                "triangles":{"type":"array","maxItems":2000000,"items":{"type":"array","minItems":3,"maxItems":3,"items":{"type":"integer","minimum":0,"maximum":999999}}}}}),
        ),
        _ => None,
    }
}
