# config/audio_graph.ron: the project's DSP graph (`dsp-graph` v1)

Spec 130 § 4, ADR-10313. Code: `regia_audio::dsp_graph` (`AudioGraphDef`, `DspGraphTargets`,
`dsp_graph_schema_fingerprint`, `migrate_dsp_graph_ron`). Registry name `dsp-graph` (format batch 3). Version 1
is new: there is no migrator and `regia upgrade-project` has nothing to rewrite; it recognizes v1 as current and
plans any other version as newer or unmigratable, so a version 2 can migrate later.

The file holds the project's control-rate **modulators**, the **modulations** that route them onto live mixer and
patch values, and the DSP graph panel's canvas **layout**. The bus tree (`config/audio.ron`, `audio-buses`) and the
patches (`.audiopatch.ron`, `audiopatch`) are not stored here and do not change. A project without the file mixes
exactly as before.

Reading: the text is capped at 1 MiB; `format_version` is peeked before the typed parse (ADR-8553), so a newer file
is refused as `dsp_graph_newer_format` whatever its body holds, and version 0 is refused as `dsp_graph_parse_failed`.
**Unknown fields are refused** everywhere (the document, every modulator and kind, every modulation and target,
the layout and its positions), and the error names the field. Forward compatibility comes from a version bump
plus a migrator, never from ignoring keys.

## Schema

```
AudioGraphDef {
    format_version: u32,                  // 1
    tick_hz: u32 = 60,                    // modulation write cap per second, 1..=240
    modulators: [ModulatorDef] = [],      // at most 64
    modulations: [ModulationDef] = [],    // at most 256, evaluated in this order
    layout: DspGraphLayout = (),
}
ModulatorDef {                            // exactly one kind field is set
    name: String,                         // unique, not blank, <= 64 bytes, no control characters
    constant: Option<(value: f32)>,                                   // finite
    lfo: Option<(shape: Sine | Triangle | Saw | Square,
                 rate_hz: f32,            // 0 < r <= 20
                 phase: f32 = 0.0)>,      // 0..=1, a fraction of a cycle
    random: Option<(rate_hz: f32,         // 0 < r <= 20; a new uniform -1..=1 value every 1/rate_hz s
                    seed: u64)>,          // the same seed gives the same series
    bus_meter: Option<(bus: String,       // a bus or send bus of config/audio.ron
                       figure: PeakDb | RmsDb,
                       attack_secs: f32 = 0.01,   // 0..=5
                       release_secs: f32 = 0.1)>, // 0..=5
    patch_param: Option<(patch: String,   // patch asset name, e.g. "audio/rover"
                         parameter: String)>,
    game_param: Option<(name: String)>,   // set by the game (Audio::dsp_set); 0 until set; name rules as above
}
ModulationDef {
    target: DspTarget,
    from: String,                         // a modulator's name
    amount: f32,                          // finite; target units per unit of curved modulator value
    curve: Option<[(f32, f32)]> = None,   // polyline (x, y); >= 2 points, x strictly increasing, finite; identity when absent
    enabled: bool = true,                 // written only when false; a disabled modulation contributes nothing
}
DspTarget = BusVolume(bus: String)                       // dB offset on the bus level
          | BusFilterCutoff(bus: String)                 // Hz, every low- and high-pass on the bus
          | SendLevel(bus: String, send: String)         // dB offset on the route bus -> send bus
          | PatchParameter(patch: String, parameter: String)
DspGraphLayout {
    nodes: {String: LayoutPos} = {},      // node key ("bus:World", "mod:wind") -> position
    notes: [(LayoutPos, String)] = [],    // canvas notes
    view: "chain" | "free" = "chain",     // a string: effects inside their bus node, or as nodes of their own
    patches: {String: {String: LayoutPos}} = {},  // patch asset name -> layer node key -> position
}
LayoutPos { x: f32, y: f32 }              // finite
```

The four targets are exactly the values the mixer already has live (tweenable) handles for. Any other target
variant (a reverb's feedback, a compressor's ratio, ...) is refused at read as `dsp_param_not_live`.

A modulated target's value in one game tick is `base + Σ amount_i · curve_i(modulator_i)`, clamped to the target's
range and slewed (spec 130 § 2.3). That law, the modulators' evaluation and the real-time rules belong to the
runtime (`v08-dsp-runtime`), not to this format.

## Checks and codes

`AudioGraphDef::from_ron` reports every rule broken at once (spec 130 § 9), each as
`{code, message, modulator?, target?}`:

| Code | Rule |
|---|---|
| `dsp_graph_newer_format` | `format_version` above 1 |
| `dsp_graph_parse_failed` | RON syntax, a missing or unknown field (named), a wrong type, version 0, text over 1 MiB |
| `dsp_param_not_live` | a target variant other than the four live targets |
| `dsp_bad_name` | a modulator or game-parameter name blank, over 64 bytes, holding a control character, or repeated; a blank bus, send, patch or parameter name |
| `dsp_bad_value` | `tick_hz` outside 1..=240; a rate outside 0 < r <= 20; a phase outside 0..=1; a follower time outside 0..=5; a value, amount, curve point or layout position that is not finite; a curve with fewer than 2 points; a modulator with no kind or more than one |
| `dsp_unknown_modulator` | a modulation's `from` names no modulator |
| `dsp_curve_not_sorted` | a curve's x values do not strictly increase |
| `dsp_too_many_modulators` | more than 64 modulators |
| `dsp_too_many_modulations` | more than 256 modulations |

`AudioGraphDef::validate_targets` checks the names against the project (`DspGraphTargets`, built from
`config/audio.ron` with `DspGraphTargets::from_bus_layout` and from the patch files with `add_patch`; a patch that
is not spawned still validates against its file):

| Code | Rule |
|---|---|
| `dsp_unknown_bus` | a target's or a `bus_meter` source's bus is not in the bus tree |
| `dsp_unknown_send` | a `SendLevel` bus has no send route to that send bus |
| `dsp_unknown_patch` | a target's or a `patch_param` source's patch is not in the project |
| `dsp_unknown_param` | the patch declares no such parameter |

Control-rate loops are legal: a `bus_meter` modulator may drive a target on the bus it listens to (each tick reads
the previous tick's meter).

## Canonical text

`AudioGraphDef::to_ron` writes pretty RON with LF line ends; reading that text and writing it again gives the same
bytes. Kind fields that are not set and `enabled: true` are not written.

## JSON Schema

The same document as JSON Schema (draft 2020-12), for tools that edit it outside the engine. RON spells the
optional kinds `Some((...))` and the targets `BusVolume(bus: "...")`; in JSON a target is an object with one key.

```json
{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "$id": "urn:regia:format:dsp-graph:1",
  "title": "dsp-graph v1 (config/audio_graph.ron)",
  "type": "object",
  "additionalProperties": false,
  "required": ["format_version"],
  "properties": {
    "format_version": { "const": 1 },
    "tick_hz": { "type": "integer", "minimum": 1, "maximum": 240, "default": 60 },
    "modulators": { "type": "array", "maxItems": 64, "items": { "$ref": "#/$defs/modulator" } },
    "modulations": { "type": "array", "maxItems": 256, "items": { "$ref": "#/$defs/modulation" } },
    "layout": { "$ref": "#/$defs/layout" }
  },
  "$defs": {
    "name": { "type": "string", "minLength": 1, "description": "non-blank UTF-8 name, at most 64 UTF-8 bytes, no control characters", "pattern": "^[^\\u0000-\\u001f\\u007f\\u0080-\\u009f]*\\S[^\\u0000-\\u001f\\u007f\\u0080-\\u009f]*$" },
    "rate": { "type": "number", "exclusiveMinimum": 0, "maximum": 20 },
    "secs": { "type": "number", "minimum": 0, "maximum": 5 },
    "pos": {
      "type": "object", "additionalProperties": false, "required": ["x", "y"],
      "properties": { "x": { "type": "number" }, "y": { "type": "number" } }
    },
    "modulator": {
      "type": "object", "additionalProperties": false, "required": ["name"],
      "minProperties": 2, "maxProperties": 2,
      "properties": {
        "name": { "$ref": "#/$defs/name" },
        "constant": {
          "type": "object", "additionalProperties": false, "required": ["value"],
          "properties": { "value": { "type": "number" } }
        },
        "lfo": {
          "type": "object", "additionalProperties": false, "required": ["shape", "rate_hz"],
          "properties": {
            "shape": { "enum": ["Sine", "Triangle", "Saw", "Square"] },
            "rate_hz": { "$ref": "#/$defs/rate" },
            "phase": { "type": "number", "minimum": 0, "maximum": 1, "default": 0 }
          }
        },
        "random": {
          "type": "object", "additionalProperties": false, "required": ["rate_hz", "seed"],
          "properties": {
            "rate_hz": { "$ref": "#/$defs/rate" },
            "seed": { "type": "integer", "minimum": 0, "maximum": 18446744073709551615 }
          }
        },
        "bus_meter": {
          "type": "object", "additionalProperties": false, "required": ["bus", "figure"],
          "properties": {
            "bus": { "type": "string", "minLength": 1 },
            "figure": { "enum": ["PeakDb", "RmsDb"] },
            "attack_secs": { "$ref": "#/$defs/secs", "default": 0.01 },
            "release_secs": { "$ref": "#/$defs/secs", "default": 0.1 }
          }
        },
        "patch_param": {
          "type": "object", "additionalProperties": false, "required": ["patch", "parameter"],
          "properties": {
            "patch": { "type": "string", "minLength": 1 },
            "parameter": { "type": "string", "minLength": 1 }
          }
        },
        "game_param": {
          "type": "object", "additionalProperties": false, "required": ["name"],
          "properties": { "name": { "$ref": "#/$defs/name" } }
        }
      }
    },
    "target": {
      "type": "object", "minProperties": 1, "maxProperties": 1,
      "properties": {
        "BusVolume": {
          "type": "object", "additionalProperties": false, "required": ["bus"],
          "properties": { "bus": { "type": "string", "minLength": 1 } }
        },
        "BusFilterCutoff": {
          "type": "object", "additionalProperties": false, "required": ["bus"],
          "properties": { "bus": { "type": "string", "minLength": 1 } }
        },
        "SendLevel": {
          "type": "object", "additionalProperties": false, "required": ["bus", "send"],
          "properties": {
            "bus": { "type": "string", "minLength": 1 },
            "send": { "type": "string", "minLength": 1 }
          }
        },
        "PatchParameter": {
          "type": "object", "additionalProperties": false, "required": ["patch", "parameter"],
          "properties": {
            "patch": { "type": "string", "minLength": 1 },
            "parameter": { "type": "string", "minLength": 1 }
          }
        }
      },
      "additionalProperties": false
    },
    "modulation": {
      "type": "object", "additionalProperties": false, "required": ["target", "from", "amount"],
      "properties": {
        "target": { "$ref": "#/$defs/target" },
        "from": { "type": "string" },
        "amount": { "type": "number" },
        "curve": {
          "type": "array", "minItems": 2,
          "items": { "type": "array", "prefixItems": [{ "type": "number" }, { "type": "number" }], "minItems": 2, "maxItems": 2 }
        },
        "enabled": { "type": "boolean", "default": true }
      }
    },
    "layout": {
      "type": "object", "additionalProperties": false,
      "properties": {
        "nodes": { "type": "object", "additionalProperties": { "$ref": "#/$defs/pos" } },
        "notes": {
          "type": "array",
          "items": { "type": "array", "prefixItems": [{ "$ref": "#/$defs/pos" }, { "type": "string" }], "minItems": 2, "maxItems": 2 }
        },
        "view": { "enum": ["chain", "free"], "default": "chain" },
        "patches": {
          "type": "object",
          "additionalProperties": { "type": "object", "additionalProperties": { "$ref": "#/$defs/pos" } }
        }
      }
    }
  }
}
```

The schema cannot say that names are unique, that `from` names a modulator, that curve x values increase, or that
numbers are finite; the reader checks those (the codes above).

## Example

The example of spec 130 § 4:

```
(
    format_version: 1,
    tick_hz: 60,
    modulators: [
        (name: "wind", lfo: Some((shape: Sine, rate_hz: 0.11, phase: 0.0))),
        (name: "loud_world", bus_meter: Some((bus: "World", figure: PeakDb,
                                              attack_secs: 0.05, release_secs: 0.4))),
    ],
    modulations: [
        (target: BusFilterCutoff(bus: "Ambience"), from: "wind",
         amount: 2200.0,
         curve: Some([(-1.0, 0.2), (1.0, 1.8)])),
        (target: SendLevel(bus: "Sfx", send: "Reverb"), from: "loud_world", amount: 3.0),
    ],
    layout: (
        nodes: { "bus:World": (x: 40.0, y: 120.0), "mod:wind": (x: -260.0, y: 90.0) },
        notes: [((x: -80.0, y: -40.0), "underwater wind bed")],
        view: "chain",
        patches: { "audio/rover": { "motor": (x: 60.0, y: 20.0) } },
    ),
)
```

The frozen fixture is `crates/regia_agent/tests/fixtures/format-corpus/dsp-graph/v1.ron` (every modulator kind,
every target, a curve, a disabled modulation, every layout field); the fuzz target `dsp_graph_ron` reads it.
