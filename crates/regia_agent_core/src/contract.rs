// SPDX-License-Identifier: MPL-2.0
//! The per-method contract (ADR-1034): one worked example, the error codes a call can answer
//! with, the size limits the dispatcher enforces before the handler runs, and the rate class.
//!
//! [`crate::schema::METHODS`] says what a method takes and returns; this table says how a call
//! can fail and how big it may be. `agent.schema` publishes both, the generated method reference
//! (`book/reference/agent-methods.md`) prints both, and `cargo xtask agent-coverage` checks that
//! every lowercase error code a contract names is documented on the method's book page.
//!
//! The dispatcher applies `check_params` to every call: `params` must be an object (or absent),
//! each [`Limit`] of the method's contract holds, and every array or string parameter without its
//! own limit stays under [`DEFAULT_MAX_ITEMS`] / [`DEFAULT_MAX_BYTES`]. Handlers keep their own
//! checks; the dispatcher's run first, so a too-large call is refused before any work starts.

use serde_json::{Map, Value, json};

use crate::protocol::{self, RpcError};

/// Codes any method can answer with, so no contract lists them: an internal failure (`F0001`),
/// bad parameters (`F0002`), a bad request envelope (`F0004`), a rate limit (`F0007`) and a
/// missing permission (`F0012`). The server adds `F0005` (not JSON), `request_too_large` (over the
/// parse budget) and `F0006` (no answer in time) before a request reaches any method.
pub const UNIVERSAL_ERRORS: &[&str] = &["F0001", "F0002", "F0004", "F0007", "F0012"];

/// Most items an array parameter may hold when its contract names no [`Limit::Items`].
pub const DEFAULT_MAX_ITEMS: usize = 65_536;

/// Most bytes a string parameter may hold when its contract names no [`Limit::Bytes`].
pub const DEFAULT_MAX_BYTES: usize = 1 << 20;

/// A limit on one top-level parameter, checked by the dispatcher before the handler runs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Limit {
    /// A number parameter is accepted only inside `min..=max`. For an array parameter (a
    /// position, a list of points) every number in it, at any nesting depth, must be inside.
    Range {
        /// Parameter name.
        param: &'static str,
        /// Smallest accepted value.
        min: f64,
        /// Largest accepted value.
        max: f64,
    },
    /// An array parameter holds at most `max` items (this replaces [`DEFAULT_MAX_ITEMS`]).
    Items {
        /// Parameter name.
        param: &'static str,
        /// Most items.
        max: usize,
    },
    /// A string parameter holds at most `max` bytes of UTF-8 (this replaces [`DEFAULT_MAX_BYTES`]).
    Bytes {
        /// Parameter name.
        param: &'static str,
        /// Most bytes.
        max: usize,
    },
}

impl Limit {
    /// The parameter the limit applies to.
    pub fn param(&self) -> &'static str {
        match *self {
            Self::Range { param, .. } | Self::Items { param, .. } | Self::Bytes { param, .. } => param,
        }
    }

    /// The limit as `agent.schema` publishes it.
    pub fn to_json(&self) -> Value {
        match *self {
            Self::Range { param, min, max } => {
                json!({ "param": param, "kind": "range", "min": min, "max": max })
            }
            Self::Items { param, max } => json!({ "param": param, "kind": "items", "max": max }),
            Self::Bytes { param, max } => json!({ "param": param, "kind": "bytes", "max": max }),
        }
    }

    /// One line for the method reference, e.g. `` `frames` in 1..=10000 ``.
    pub fn describe(&self) -> String {
        match *self {
            Self::Range { param, min, max } => format!("`{param}` in {min}..={max}"),
            Self::Items { param, max } => format!("`{param}` at most {max} items"),
            Self::Bytes { param, max } => format!("`{param}` at most {max} bytes"),
        }
    }

    /// Why `value` breaks the limit, or `None` when it holds. A value of another JSON type is
    /// left to the handler (it answers `F0002` with the type it wanted).
    fn violation(&self, value: &Value) -> Option<String> {
        match *self {
            Self::Range { param, min, max } => {
                // Arrays nest (a polyline is an array of positions); walk them without recursion.
                let mut pending = vec![value];
                while let Some(value) = pending.pop() {
                    match value {
                        Value::Array(items) => pending.extend(items),
                        number => {
                            if let Some(number) = number.as_f64()
                                && !(min..=max).contains(&number)
                            {
                                return Some(format!("`{param}` must be in {min}..={max} (got {number})"));
                            }
                        }
                    }
                }
                None
            }
            Self::Items { param, max } => {
                let len = value.as_array()?.len();
                (len > max).then(|| format!("`{param}` holds {len} items; at most {max}"))
            }
            Self::Bytes { param, max } => {
                let len = value.as_str()?.len();
                (len > max).then(|| format!("`{param}` is {len} bytes; at most {max}"))
            }
        }
    }
}

/// How a call counts against the rate limits in `.regia/agent.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cost {
    /// Constant or small work; only mutating calls count (`rate_limit_per_second`).
    Light,
    /// Walks the whole world, encodes or decodes images, or spans many frames. Counts against
    /// `heavy_rate_limit_per_second` as well, read-only or not.
    Heavy,
}

impl Cost {
    /// The name `agent.schema` publishes (`"light"` or `"heavy"`).
    pub fn name(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Heavy => "heavy",
        }
    }
}

/// One method's contract.
#[derive(Debug, Clone, Copy)]
pub struct MethodContract {
    /// JSON-RPC method name; one row per [`crate::schema::METHODS`] entry.
    pub method: &'static str,
    /// A typical call's `params`, as JSON text. It names only declared params, includes every
    /// required one, and each value has the declared kind.
    pub example: &'static str,
    /// Every `data.code` the method can answer with besides [`UNIVERSAL_ERRORS`], sorted.
    pub errors: &'static [&'static str],
    /// The dispatcher-enforced limits.
    pub limits: &'static [Limit],
    /// The rate class.
    pub cost: Cost,
}

impl MethodContract {
    /// The parsed example (`{}` if the text does not parse; a unit test keeps every example valid).
    pub fn example_json(&self) -> Value {
        serde_json::from_str(self.example).unwrap_or_else(|_| Value::Object(Map::new()))
    }

    /// The contract fields `agent.schema` adds to the method's entry.
    pub fn to_json(&self) -> Value {
        json!({
            "example": self.example_json(),
            "errors": self.errors,
            "limits": self.limits.iter().map(Limit::to_json).collect::<Vec<_>>(),
            "cost": self.cost.name(),
        })
    }
}

const fn c(
    method: &'static str,
    example: &'static str,
    errors: &'static [&'static str],
    limits: &'static [Limit],
) -> MethodContract {
    MethodContract {
        method,
        example,
        errors,
        limits,
        cost: Cost::Light,
    }
}

const fn heavy(
    method: &'static str,
    example: &'static str,
    errors: &'static [&'static str],
    limits: &'static [Limit],
) -> MethodContract {
    MethodContract {
        method,
        example,
        errors,
        limits,
        cost: Cost::Heavy,
    }
}

const fn range(param: &'static str, min: f64, max: f64) -> Limit {
    Limit::Range { param, min, max }
}

const fn items(param: &'static str, max: usize) -> Limit {
    Limit::Items { param, max }
}

const fn bytes(param: &'static str, max: usize) -> Limit {
    Limit::Bytes { param, max }
}

/// Inclusive bounds for the four `anim.clip_report` cook tolerances.
///
/// The minimum is the smallest positive `f32`. Zero is outside the range: the handler stores
/// an `f32` and rejects a non-positive value, so an inclusive minimum of 0 would let the
/// dispatcher accept a call the handler refuses.
pub const CLIP_REPORT_TOLERANCE_MIN: f64 = f32::MIN_POSITIVE as f64;

/// Inclusive maximum for an `anim.clip_report` cook tolerance.
pub const CLIP_REPORT_TOLERANCE_MAX: f64 = 1000.0;

/// Every method's contract, in schema order.
pub const CONTRACTS: &[MethodContract] = &[
    c(
        "agent.hello",
        r#"{ "client": "claude", "model": "opus" }"#,
        &[],
        &[],
    ),
    c(
        "agent.toolsets",
        r#"{"action":"list"}"#,
        &["tool_scope_denied", "unknown_toolset"],
        &[items("names", 256), bytes("check_method", 1024)],
    ),
    c(
        "agent.find_methods",
        r#"{"query":"shadow","limit":20}"#,
        &[],
        &[bytes("query", 1024)],
    ),
    c(
        "agent.find_tool",
        r#"{"query":"shadow","read_only":true,"limit":20}"#,
        &["unknown_toolset"],
        &[bytes("query", 1024), bytes("tag", 256), bytes("toolset", 256)],
    ),
    c(
        "agent.describe_tool",
        r#"{"name":"scene.spawn"}"#,
        &["F0003"],
        &[],
    ),
    c(
        "agent.call_tool",
        r#"{"name":"scene.spawn","params":{}}"#,
        &["F0003"],
        &[],
    ),
    c(
        "agent.reply_page",
        r#"{"reply":"r1","offset":65000}"#,
        &["F0003"],
        &[bytes("reply", 64)],
    ),
    c(
        "agent.steps",
        r#"{"steps":[{"method":"play.pause"},{"method":"play.step","params":{"frames":5}},{"method":"seeing.screenshot","params":{"format":"jpeg","max_width":512}}]}"#,
        &["F0003"],
        &[items("steps", 64)],
    ),
    c("agent.guide", r#"{ "topic": "testing" }"#, &["F0003"], &[]),
    c("agent.schema", r#"{ "method": "scene.spawn" }"#, &["F0003"], &[]),
    c("agent.changes", r#"{ "since": 0, "limit": 200 }"#, &[], &[]),
    c("project.info", r#"{}"#, &[], &[]),
    c(
        "types.list",
        r#"{ "filter": "transform", "component": true }"#,
        &[],
        &[bytes("filter", 256)],
    ),
    c("types.describe", r#"{ "type": "Transform" }"#, &["F0003"], &[]),
    c("resources.list", r#"{}"#, &[], &[]),
    c("errors.explain", r#"{ "code": "F0012" }"#, &["F0003"], &[]),
    c(
        "scene.query_entities",
        r#"{ "name": "Rock*", "component": "Transform", "limit": 50 }"#,
        &["F0003"],
        &[range("limit", 0.0, 10000.0), bytes("name", 256)],
    ),
    c(
        "scene.get_entity",
        r#"{ "entity": 4294967296, "components": ["Transform"] }"#,
        &["F0003"],
        &[items("components", 256)],
    ),
    c(
        "scene.set_property",
        r#"{ "entity": 4294967296, "component": "Transform", "path": "translation.y", "value": 5.0, "dry_run": true }"#,
        &["F0003"],
        &[bytes("path", 1024)],
    ),
    c(
        "scene.spawn",
        r#"{ "name": "Agent Rock", "components": {} }"#,
        &["F0003"],
        &[],
    ),
    c(
        "scene.spawn_primitive",
        r#"{ "shape": "ramp", "params": { "size": [6.0, 1.5, 3.0] }, "transform": { "translation": [0.0, 0.75, -8.0], "euler_deg": [0.0, 90.0, 0.0] }, "name": "Loading ramp", "color": [0.6, 0.6, 0.65] }"#,
        &["F0003"],
        &[],
    ),
    c("scene.despawn", r#"{ "entity": 17 }"#, &["F0003"], &[]),
    c(
        "scene.duplicate",
        r#"{ "entity": 17, "parent": 3 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "scene.reparent",
        r#"{ "entity": 17, "parent": 3 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "scene.add_component",
        r#"{ "entity": 17, "component": "Marker", "value": { "value": 9.0 } }"#,
        &["F0003"],
        &[],
    ),
    c(
        "scene.remove_component",
        r#"{ "entity": 17, "component": "Marker" }"#,
        &["F0003"],
        &[],
    ),
    c(
        "scene.apply_edits",
        r#"{ "edits": [{ "op": "add_component", "entity": 17, "component": "Marker", "value": { "value": 9.0 } }, { "op": "set_property", "entity": 17, "component": "Marker", "path": "value", "value": 4.0 }, { "op": "spawn", "name": "Added" }], "dry_run": false }"#,
        &["F0003", "F0014"],
        &[items("edits", 4096)],
    ),
    heavy("scene.serialize", r#"{}"#, &[], &[]),
    c(
        "assets.list",
        r#"{ "query": "helmet", "kind": "CpuMesh", "folder": "khronos", "limit": 200 }"#,
        &["F0016"],
        &[range("limit", 0.0, 10000.0)],
    ),
    c(
        "assets.describe",
        r#"{ "asset": "assets/khronos/DamagedHelmet.glb" }"#,
        &["F0016"],
        &[],
    ),
    c(
        "assets.load",
        r#"{ "asset": "assets/khronos/DamagedHelmet.glb" }"#,
        &["F0013", "F0016"],
        &[],
    ),
    c(
        "assets.reload",
        r#"{ "asset": "assets/khronos/helmet.glb" }"#,
        &["F0016"],
        &[],
    ),
    heavy(
        "assets.skin_check",
        r#"{ "mesh": "pilot.glb#mesh/body/primitive_0", "skeleton": "pilot.glb#skeleton/hips", "clip": "pilot.glb#clip/run", "time": 0.4 }"#,
        &["F0013", "F0016"],
        &[],
    ),
    c(
        "assets.status",
        r#"{ "asset": "assets/khronos/helmet.glb" }"#,
        &["F0016"],
        &[],
    ),
    c("assets.watch_status", r#"{ "limit": 2 }"#, &[], &[]),
    heavy(
        "seeing.screenshot",
        r#"{"target": "window", "timeout_ms": 30000}"#,
        &[
            "F0003",
            "F0011",
            "F0013",
            "F0016",
            "overlay_needs_editor",
            "screenshot_camera_not_rendered",
            "screenshot_no_ui_layer",
            "screenshot_no_view",
            "screenshot_not_a_camera",
        ],
        &[range("max_width", 64.0, 4096.0)],
    ),
    heavy(
        "seeing.capture_sequence",
        r#"{"frames": 4, "every_n": 5, "timeout_ms": 60000}"#,
        &["F0003", "F0011", "F0015", "too_many_pending"],
        &[range("every_n", 1.0, 3600.0)],
    ),
    heavy(
        "seeing.contact_sheet",
        r#"{"path": "assets/khronos/DamagedHelmet.glb", "angles": 4}"#,
        &["F0003", "F0011", "F0015", "F0016", "too_many_pending"],
        &[],
    ),
    heavy(
        "seeing.compare_images",
        r#"{"a": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==", "b": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==" }"#,
        &[],
        &[bytes("a", 33554432), bytes("b", 33554432)],
    ),
    heavy(
        "seeing.reference_trace",
        r#"{"scene": "current", "width": 640, "height": 360, "spp": 1024}"#,
        &["F0003", "F0011", "F0013", "too_many_pending"],
        &[
            range("width", 1.0, 4096.0),
            range("height", 1.0, 4096.0),
            range("spp", 1.0, 1048576.0),
            range("max_bounces", 1.0, 1024.0),
            items("aovs", 32),
        ],
    ),
    heavy(
        "seeing.compare",
        r#"{"a": {"job": 1}, "b": "/tmp/frame_hdr.exr", "aov": "beauty", "ev100": 12.5}"#,
        &["F0003", "F0013"],
        &[range("ppd", 1.0, 500.0)],
    ),
    c("seeing.pick_entity", r#"{"x": 640, "y": 360}"#, &["F0013"], &[]),
    heavy("seeing.memory_report", r#"{"top": 20}"#, &["F0011"], &[]),
    c("assets.texture_memory", r#"{ "top": 3 }"#, &["F0003"], &[]),
    c(
        "registry.query",
        r#"{ "tags": ["biome=forest"], "type": "CookedMesh", "limit": 20 }"#,
        &[
            "registry_bad_query",
            "registry_bad_tag",
            "registry_not_loaded",
            "registry_unreadable",
        ],
        &[
            items("tags", 64),
            range("limit", 1.0, 5000.0),
            bytes("path", 1024),
        ],
    ),
    c(
        "registry.describe",
        r#"{ "asset": "assets/props/tree.glb" }"#,
        &[
            "registry_bad_query",
            "registry_not_loaded",
            "registry_unknown_asset",
            "registry_unreadable",
        ],
        &[],
    ),
    c(
        "registry.dependencies",
        r#"{ "asset": "assets/props/tree.glb", "transitive": true }"#,
        &[
            "registry_bad_query",
            "registry_not_loaded",
            "registry_unknown_asset",
            "registry_unreadable",
        ],
        &[],
    ),
    c(
        "registry.referencers",
        r#"{ "asset": "assets/textures/bark.png", "transitive": true }"#,
        &[
            "registry_bad_query",
            "registry_not_loaded",
            "registry_unknown_asset",
            "registry_unreadable",
        ],
        &[],
    ),
    c(
        "registry.tags",
        r#"{ "key": "biome" }"#,
        &["registry_bad_query", "registry_not_loaded", "registry_unreadable"],
        &[],
    ),
    c(
        "assets.load_progress",
        r#"{ "set": "map:switchbacks" }"#,
        &["F0011"],
        &[],
    ),
    c("assets.handles", r#"{ "kind": "Note" }"#, &["F0016"], &[]),
    c("render.boot_timeline", r#"{}"#, &[], &[]),
    c("render.pipeline_warm", r#"{}"#, &["F0011"], &[]),
    c("render.scene_ready", r#"{}"#, &["F0011"], &[]),
    c(
        "render.memory_budget",
        r#"{ "tier": "minimum", "set": "map:bore_twelve" }"#,
        &["F0011"],
        &[],
    ),
    c("render.get_texture_streaming_policy", r#"{}"#, &[], &[]),
    c(
        "render.set_texture_streaming_policy",
        r#"{ "eager": true, "budget_mib": 512, "max_px": 2048 }"#,
        &[],
        &[],
    ),
    c("render.memory_pressure", r#"{}"#, &[], &[]),
    c("play.pause", r#"{}"#, &["F0018"], &[]),
    c("play.resume", r#"{}"#, &["F0018"], &[]),
    c(
        "play.step",
        r#"{"frames": 10}"#,
        &["F0009", "F0018", "stage_changed"],
        &[range("frames", 1.0, 10000.0)],
    ),
    c("play.set_time_scale", r#"{"scale": 0.5}"#, &["F0018"], &[]),
    c(
        "play.inject_input",
        r#"{"events": [{"type": "key", "key": "KeyW", "text": "w", "state": "pressed"}, {"type": "cursor", "x": 400, "y": 300}], "actions": [{"action": "Jump", "value": 1.0}] }"#,
        &["F0003", "F0013", "play_gate_text", "play_inject_no_gamepads"],
        &[items("events", 1024), items("actions", 1024)],
    ),
    c("input.spacemouse_status", r#"{}"#, &["F0013"], &[]),
    c("input.devices", r#"{}"#, &["F0013"], &[]),
    c(
        "input.rebind_state",
        r#"{}"#,
        &["F0003", "F0013", "input_not_installed", "rebind_unknown_context"],
        &[],
    ),
    c(
        "input.rebind_axis",
        r#"{ "context": "Gameplay", "action": "Move", "slot": "gamepad", "dead_zone": 0.2, "invert_y": true }"#,
        &[
            "F0003",
            "F0013",
            "input_not_installed",
            "rebind_bad_tuning",
            "rebind_not_tunable",
            "rebind_unknown_action",
            "rebind_unknown_context",
        ],
        &[],
    ),
    c(
        "input.rebind_save",
        r#"{ "profile": "left_hand" }"#,
        &[
            "F0013",
            "input_not_installed",
            "rebind_bad_profile",
            "rebind_save_failed",
        ],
        &[],
    ),
    c(
        "input.rebind_load",
        r#"{ "profile": "left_hand" }"#,
        &[
            "F0003",
            "F0013",
            "input_not_installed",
            "rebind_bad_profile",
            "rebind_profile_corrupt",
            "rebind_profile_missing",
        ],
        &[],
    ),
    c(
        "input.rebind_profiles",
        r#"{}"#,
        &["F0013", "input_not_installed"],
        &[],
    ),
    c(
        "input.rebind",
        r#"{ "context": "Gameplay", "action": "Jump", "mode": "single" }"#,
        &[
            "F0003",
            "F0013",
            "input_not_installed",
            "rebind_bad_mode",
            "rebind_bad_plan",
            "rebind_not_pending",
            "rebind_shift_clash",
            "rebind_shift_edge",
            "rebind_stale_plan",
            "rebind_swap_ambiguous",
            "rebind_unknown_action",
            "rebind_unknown_context",
        ],
        &[],
    ),
    c(
        "input.rebind_cancel",
        r#"{}"#,
        &["F0013", "input_not_installed", "rebind_not_pending"],
        &[],
    ),
    c(
        "input.rebind_reset",
        r#"{ "context": "Gameplay", "action": "Jump" }"#,
        &[
            "F0003",
            "F0013",
            "input_not_installed",
            "rebind_no_default",
            "rebind_unknown_context",
        ],
        &[],
    ),
    c(
        "input.spacemouse_inject",
        r#"{"rotation": [0, 1, 0], "frames": 30}"#,
        &["F0013"],
        &[
            items("translation", 3),
            items("rotation", 3),
            range("frames", 1.0, 4294967295.0),
            items("buttons", 32),
        ],
    ),
    c("input.spacemouse_nav_defaults", r#"{}"#, &[], &[]),
    c(
        "play.wait_until",
        r#"{"condition": {"resource": "Time", "path": "frame", "op": "gte", "value": 1}, "timeout_ms": 5000}"#,
        &["F0014", "too_many_pending"],
        &[],
    ),
    c(
        "play.expect",
        r#"{"assertions": [{"name": "clock runs", "condition": {"resource": "Time", "path": "frame", "op": "gte", "value": 0}}] }"#,
        &[],
        &[items("assertions", 256)],
    ),
    c("play.get_diagnostics", r#"{}"#, &[], &[]),
    heavy(
        "play.hitch_report",
        r#"{"seconds": 10, "warmup_s": 2, "drive": "chase" }"#,
        &["F0017"],
        &[range("seconds", 0.1, 600.0)],
    ),
    heavy(
        "play.replay_budget",
        r#"{"replay": "tests/replays/first-level.regiademo", "budget": {"p95_ms": 16.6, "max_ms": 50}, "timeout_ms": 600000}"#,
        &[
            "F0017",
            "budget_exceeded",
            "budget_invalid",
            "replay_desync",
            "replay_not_found",
            "replay_stalled",
            "replay_unplayable",
        ],
        &[],
    ),
    c(
        "logs.read",
        r#"{ "since": 0, "level": "info", "target": "regia_agent", "contains": "screenshot", "limit": 200 }"#,
        &[],
        &[
            bytes("contains", 1024),
            bytes("target", 1024),
            bytes("session", 1024),
        ],
    ),
    c("events.list", r#"{}"#, &[], &[]),
    c("events.read", r#"{ "since": 0 }"#, &[], &[]),
    c(
        "diagnostics.crash_reports",
        r#"{ "name": "crash-2026-10-06_12-34-56.txt" }"#,
        &["F0003"],
        &[],
    ),
    c("fuzz.targets", r#"{}"#, &[], &[]),
    heavy(
        "fuzz.run",
        r#"{ "target": "statetree", "seed": 7, "iterations": 500 }"#,
        &["F0003", "F0016"],
        &[
            range("iterations", 1.0, 5000.0),
            bytes("target", 256),
            bytes("path", 4096),
        ],
    ),
    heavy(
        "feedback.capture",
        r#"{ "category": "visual", "note": "hull flickers at the gate", "screenshot": true, "include": ["logs", "content"] }"#,
        &["F0003"],
        &[bytes("note", 65536)],
    ),
    c(
        "feedback.list",
        r#"{ "name": "feedback-2026-10-11_14-02-31-visual.zip" }"#,
        &["F0003"],
        &[],
    ),
    c(
        "privacy.scrub_preview",
        r#"{ "text": "(\n    token: \"tok-1234\",\n    volume: 0.5,\n)", "mode": "settings" }"#,
        &[],
        &[bytes("text", 262_144), bytes("mode", 16)],
    ),
    c(
        "telemetry.get_last_summary",
        r#"{ "session": true }"#,
        &["F0003"],
        &[],
    ),
    c("telemetry.live", r#"{}"#, &["F0003"], &[]),
    c("scripts.list", r#"{}"#, &["F0003"], &[]),
    c("scripts.get", r#"{ "entity": 17 }"#, &["F0003"], &[]),
    c("camera.get", r#"{}"#, &["F0003"], &[]),
    c("camera.set_mode", r#"{ "mode": "overhead" }"#, &["F0003"], &[]),
    c(
        "camera.blend_to",
        r#"{ "translation": [0.0, 2.0, 5.0], "duration": 1.0, "curve": "sine_in_out" }"#,
        &["F0003"],
        &[],
    ),
    c(
        "settings.get",
        r#"{ "path": "input.sensitivity" }"#,
        &["F0003"],
        &[bytes("path", 256)],
    ),
    c(
        "settings.set",
        r#"{ "path": "audio.master", "value": 0.6 }"#,
        &["F0003"],
        &[bytes("path", 256)],
    ),
    c(
        "scene.spawn_prefab",
        r#"{ "prefab": "asset:67e55044-10b1-426f-9247-bb680e5fe0c8" }"#,
        &["F0003", "bad_guid", "spawn_refused"],
        &[bytes("prefab", 128), bytes("root_guid", 128)],
    ),
    c(
        "scene.spawn_model",
        r#"{ "path": "models/tank.glb", "transform": { "translation": [0, 0, 5] } }"#,
        &[
            "F0003",
            "asset_server_missing",
            "chunk_not_mounted",
            "model_not_found",
            "model_spawner_missing",
        ],
        &[bytes("path", 1024)],
    ),
    c(
        "level.open",
        r#"{ "level": "asset:67e55044-10b1-426f-9247-bb680e5fe0c8", "mode": "additive" }"#,
        &["F0003", "bad_guid", "level_not_found"],
        &[bytes("level", 128)],
    ),
    c(
        "level.unload",
        r#"{ "level": "asset:67e55044-10b1-426f-9247-bb680e5fe0c8" }"#,
        &["F0003", "bad_guid"],
        &[bytes("level", 128)],
    ),
    c(
        "level.status",
        r#"{ "level": "asset:67e55044-10b1-426f-9247-bb680e5fe0c8" }"#,
        &["F0003", "bad_guid", "level_not_found"],
        &[bytes("level", 128)],
    ),
    c("rules.get", r#"{}"#, &["F0003"], &[]),
    c("timers.list", r#"{}"#, &[], &[]),
    c("tweens.list", r#"{}"#, &[], &[]),
    c("perf_overlay.get", r#"{}"#, &[], &[]),
    c(
        "perf_overlay.toggle",
        r#"{ "mode": "detailed" }"#,
        &["F0003"],
        &[],
    ),
    c("render.get_profile", r#"{}"#, &["F0003"], &[]),
    c("quality.get_detected", r#"{}"#, &[], &[]),
    c("quality.get_startup_classification", r#"{}"#, &[], &[]),
    c(
        "quality.detect",
        r#"{"adapter": {"name": "NVIDIA GeForce RTX 4070", "vendor": 4318, "vram_mb": 12282}, "apply": false}"#,
        &["F0003"],
        &[],
    ),
    c("quality.get_terrain_vt_policy", r#"{}"#, &[], &[]),
    c("quality.set_terrain_vt_policy", r#"{ "high": true }"#, &[], &[]),
    c(
        "render.set_profile",
        r#"{ "preset": "MobileLow", "post": true }"#,
        &["F0003"],
        &[
            range("cloud_samples", 1.0, 16.0),
            range("cloud_step_percent", 1.0, 400.0),
            range("cloud_max_divisor", 1.0, 8.0),
        ],
    ),
    c(
        "render.mesh_lod",
        r#"{ "radius": 6.2, "thresholds": [2.4, 0.9, 0.3, 0], "height": 1440 }"#,
        &["F0003"],
        &[items("thresholds", 16), range("height", 1.0, 16384.0)],
    ),
    c("render.get_sssr_cutoff", r#"{}"#, &[], &[]),
    c("render.set_sssr_cutoff", r#"{ "cutoff": 0.7 }"#, &[], &[]),
    c("render.get_calibration", r#"{}"#, &[], &[]),
    c(
        "render.set_calibration",
        r#"{ "black_level": 0.35, "gamma": 2.3 }"#,
        &[],
        &[],
    ),
    c(
        "ui.layers",
        r#"{ "action": "push", "entity": 4294967310, "mode": "ui_only" }"#,
        &["already_layer", "no_layers", "not_a_layer", "unknown_entity"],
        &[],
    ),
    c(
        "ui.accessibility",
        r#"{ "text_scale": 1.25, "reduced_motion": true }"#,
        &["ui_bad_flag", "ui_bad_text_scale"],
        &[],
    ),
    c(
        "ui.os_accessibility",
        r#"{ "simulate": { "high_contrast": true, "text_scale": 1.25 } }"#,
        &["bad_os_accessibility"],
        &[],
    ),
    c(
        "ui.fuzzy",
        r#"{ "query": "fb", "items": ["fabric", "foo_bar"], "limit": 5 }"#,
        &["bad_items", "bad_limit", "bad_query"],
        &[],
    ),
    c(
        "ui.set_anchor_preset",
        r#"{ "entity": 4294967310, "preset": "bottom_right", "offsets": [0, 0, 16, 16] }"#,
        &[
            "bad_entity",
            "bad_offsets",
            "bad_preset",
            "size_required",
            "unknown_entity",
        ],
        &[],
    ),
    c(
        "ui.set_disabled",
        r#"{ "entity": 4294967310, "disabled": true, "recursive": true }"#,
        &["bad_entity", "bad_flag", "unknown_entity"],
        &[],
    ),
    c(
        "ui.debug_overlay",
        r#"{ "enabled": true, "outlines": true }"#,
        &["bad_entity", "bad_flag", "unknown_entity"],
        &[],
    ),
    c(
        "ui.play_anim",
        r#"{ "action": "list" }"#,
        &[
            "bad_action",
            "bad_animation",
            "bad_entity",
            "bad_flag",
            "bad_time",
            "unknown_animation",
            "unknown_entity",
        ],
        &[],
    ),
    c(
        "ui.sounds",
        r#"{ "sounds": { "hover": "ui_hover", "press": "ui_press" } }"#,
        &["bad_flag", "bad_max", "bad_sounds"],
        &[],
    ),
    c(
        "ui.tree",
        r#"{ "entity": 4294967310, "action": "query" }"#,
        &[
            "bad_action",
            "bad_entity",
            "bad_key",
            "bad_tree",
            "no_tree",
            "unknown_entity",
            "unknown_node",
        ],
        &[],
    ),
    c(
        "ui.color_picker",
        r##"{ "entity": 4294967310, "hex": "#336699" }"##,
        &["bad_color", "bad_entity", "unknown_entity"],
        &[],
    ),
    c(
        "ui.soft_cursor",
        r#"{ "enabled": true, "speed": 900.0 }"#,
        &["bad_cursor", "bad_flag"],
        &[],
    ),
    c("ui.keyboard", r#"{ "mode": "auto" }"#, &["bad_mode"], &[]),
    c(
        "ui.text_style",
        r##"{ "entity": 4294967310, "effects": [{ "color": "#000000", "width": 2.0 }] }"##,
        &[
            "bad_color",
            "bad_effect",
            "bad_entity",
            "bad_feature",
            "bad_param",
            "bad_span",
            "no_text",
            "unknown_entity",
        ],
        &[],
    ),
    c("ui.touch_live", r#"{ "enabled": true }"#, &["bad_flag"], &[]),
    c(
        "ui.search_box",
        r#"{ "entity": 4294967310, "query": "file" }"#,
        &["bad_entity", "bad_query", "no_search_box", "unknown_entity"],
        &[],
    ),
    c(
        "ui.progress_dialog",
        r#"{ "entity": 4294967310, "progress": 0.5, "status": "Baking" }"#,
        &["bad_entity", "bad_param", "no_progress_dialog", "unknown_entity"],
        &[],
    ),
    c(
        "ui.lobby_list",
        r#"{ "action": "join", "lobby": "42" }"#,
        &[
            "bad_action",
            "bad_entity",
            "bad_param",
            "no_game_widget",
            "no_lobby_driver",
            "unknown_entity",
        ],
        &[],
    ),
    c(
        "ui.lobby_room",
        r#"{}"#,
        &["bad_entity", "no_game_widget", "unknown_entity"],
        &[],
    ),
    c(
        "ui.lobby_chat",
        r#"{}"#,
        &["bad_entity", "no_game_widget", "unknown_entity"],
        &[],
    ),
    c(
        "ui.lobby_join",
        r#"{}"#,
        &["bad_entity", "no_game_widget", "unknown_entity"],
        &[],
    ),
    c(
        "ui.scoreboard",
        r#"{ "action": "sort", "column": 0 }"#,
        &[
            "bad_action",
            "bad_entity",
            "bad_param",
            "no_game_widget",
            "unknown_entity",
        ],
        &[],
    ),
    c(
        "ui.radar",
        r#"{ "action": "set", "range": 75.0 }"#,
        &[
            "bad_action",
            "bad_entity",
            "bad_param",
            "no_game_widget",
            "unknown_entity",
        ],
        &[],
    ),
    c(
        "ui.world_markers",
        r#"{ "action": "add", "position": [0.0, 1.0, -10.0], "label": "Objective", "clamp_to_edge": true }"#,
        &[
            "bad_action",
            "bad_color",
            "bad_entity",
            "bad_param",
            "no_game_widget",
            "no_world_position",
            "unknown_entity",
        ],
        &[],
    ),
    c(
        "ui.target_bracket",
        r#"{ "action": "lock", "position": [0.0, 1.0, -100.0], "speed": 300.0, "velocity": [10.0, 0.0, 0.0] }"#,
        &[
            "bad_action",
            "bad_color",
            "bad_entity",
            "bad_param",
            "no_game_widget",
            "no_world_position",
            "unknown_entity",
        ],
        &[],
    ),
    c(
        "ui.data_grid",
        r#"{ "entity": 4294967310, "action": "sort", "column": 0 }"#,
        &[
            "bad_action",
            "bad_entity",
            "bad_grid",
            "bad_param",
            "no_grid",
            "unknown_entity",
        ],
        &[],
    ),
    c(
        "ui.material",
        r#"{ "entity": 4294967310, "kind": "shine" }"#,
        &[
            "bad_color",
            "bad_entity",
            "bad_material",
            "bad_param",
            "unknown_entity",
        ],
        &[],
    ),
    c(
        "ui.touch",
        r#"{ "samples": [{ "id": 1, "stage": "down", "pos": [0, 0], "time": 0.0 }, { "id": 1, "stage": "up", "pos": [0, -150], "time": 0.1 }] }"#,
        &["bad_config", "bad_samples"],
        &[],
    ),
    c(
        "ui.tween",
        r#"{ "action": "start", "entity": 4294967310, "property": "opacity", "from": 0.0, "to": 1.0, "duration": 0.5, "delay": 0.0, "ease": "quad_out" }"#,
        &[
            "bad_action",
            "bad_duration",
            "bad_ease",
            "bad_entity",
            "bad_kind",
            "bad_mode",
            "bad_spring",
            "bad_value",
            "missing_entity",
            "missing_property",
            "no_tweens",
            "too_many_tweens",
            "unknown_entity",
            "unknown_property",
        ],
        &[],
    ),
    c(
        "ui.list",
        r#"{ "entity": 4294967310, "action": "items", "start": 0, "limit": 50 }"#,
        &[
            "index_out_of_range",
            "no_selection",
            "not_a_list",
            "unknown_entity",
        ],
        &[items("indices", 4096)],
    ),
    c(
        "ui.scroll_to",
        r#"{ "entity": 4294967310, "index": 40, "align": "center" }"#,
        &[
            "index_out_of_range",
            "no_selection",
            "not_a_list",
            "not_scrollable",
            "unknown_entity",
        ],
        &[],
    ),
    c(
        "render.camera_cut",
        r#"{"cut": true, "exposure": "snap" }"#,
        &["F0003"],
        &[],
    ),
    c(
        "render.sequence",
        r#"{"action": "seek", "time": 2.0}"#,
        &["F0003"],
        &[bytes("ron", 16777216)],
    ),
    c(
        "camera.set_path",
        r#"{"path": {"interp": "CatmullRom", "keys": [{"time": 0, "position": [0, 2, 12]}, {"time": 2, "position": [4, 2, 7]}, {"time": 4, "position": [6, 2, 3]}], "look_at": {"Point": [0, 1.5, 0]}}, "fov": [{"time": 0, "value": 40}, {"time": 4, "value": 28, "ease": "Smooth"}], "fade_in": 0.5, "preview": 5}"#,
        &["F0003"],
        &[range("preview", 0.0, 64.0)],
    ),
    c(
        "camera.raycast",
        r#"{"u": 0.5, "v": 0.5}"#,
        &["F0003"],
        &[
            range("u", 0.0, 1.0),
            range("v", 0.0, 1.0),
            items("skip", 1024),
            items("layers", 256),
        ],
    ),
    c(
        "ui.query",
        r#"{ "type": "Button", "text_contains": "play", "limit": 20 }"#,
        &["F0003", "F0013"],
        &[range("limit", 1.0, 1000.0)],
    ),
    c("ui.state", r#"{}"#, &["F0003", "F0013"], &[]),
    c(
        "ui.click",
        r#"{ "name": "play_button", "count": 1 }"#,
        &["F0003", "F0013"],
        &[range("count", 1.0, 8.0)],
    ),
    c("ui.focus", r#"{ "name": "settings" }"#, &["F0003", "F0013"], &[]),
    c(
        "ui.type",
        r#"{ "type": "TextInput", "text": "hello", "keys": ["Enter"] }"#,
        &["F0003", "F0013"],
        &[bytes("text", 65536), items("keys", 256)],
    ),
    c(
        "ui.set_value",
        r#"{ "name": "volume_slider", "value": 0.5 }"#,
        &["F0003", "F0013"],
        &[bytes("value", 65536)],
    ),
    heavy(
        "render.out_start",
        r#"{"out": "/tmp/shot1", "frames": 120, "fps": 30, "width": 1080, "height": 1920, "supersample": 2, "layout": "portrait", "format": "png", "cuts": [60], "warmup_frames": 10}"#,
        &[
            "F0009",
            "F0011",
            "F0013",
            "F0018",
            "F0019",
            "aov_format_unsupported",
            "unknown_aov",
        ],
        &[
            range("frames", 1.0, 1000000.0),
            range("width", 1.0, 8192.0),
            range("height", 1.0, 8192.0),
            range("fps", 1.0, 1000000.0),
            range("fps_den", 1.0, 100000.0),
            range("supersample", 1.0, 4.0),
            range("warmup_frames", 0.0, 10000.0),
            range("settle_frames", 0.0, 10000.0),
            items("cuts", 4096),
            items("time_map", 4096),
            bytes("name", 64),
            range("subframes", 1.0, 64.0),
            range("shutter_angle", 0.001, 360.0),
            range("bit_depth", 8.0, 16.0),
            range("writers", 0.0, 16.0),
            items("aovs", 9),
        ],
    ),
    c(
        "render.out_progress",
        r#"{"job": 1, "hashes": true }"#,
        &["F0003"],
        &[],
    ),
    c("render.out_cancel", r#"{"job": 1}"#, &["F0003"], &[]),
    heavy(
        "render.out_job",
        r#"{"file": "cinematics/trailer.render_job.ron", "date": "2026-10-28", "dry_run": true}"#,
        &[
            "F0009",
            "F0011",
            "F0018",
            "F0019",
            "aov_format_unsupported",
            "render_job_bad_path",
            "render_job_bad_source",
            "render_job_invalid",
            "render_job_no_camera",
            "render_job_no_date",
            "render_job_no_source",
            "render_job_parse",
            "render_job_path_clash",
            "render_job_preroll_cap",
            "render_job_setup_failed",
            "render_job_unbound",
            "render_job_unknown_marker",
            "render_job_unknown_shot",
            "render_job_unreadable",
            "render_job_version",
            "unknown_aov",
        ],
        &[bytes("date", 10), bytes("job", 1_048_576), bytes("file", 4096)],
    ),
    heavy(
        "render.scene",
        r#"{"camera": "cinematics/flyover.shots.ron", "name": "flyover", "output": {"width": 1280, "height": 720}, "dry_run": true}"#,
        &[
            "F0009",
            "F0011",
            "F0018",
            "F0019",
            "aov_format_unsupported",
            "golden_path_denied",
            "media_encode_unavailable",
            "path_outside_project",
            "scene_not_open",
            "scene_render_bad_camera",
            "scene_render_bad_output",
            "scene_render_invalid",
            "scene_render_not_found",
            "scene_render_unknown_key",
            "unknown_aov",
        ],
        &[bytes("scene", 4096), bytes("name", 64), bytes("out", 4096)],
    ),
    c("level.get_look", r#"{}"#, &["F0003"], &[]),
    c(
        "level.set_look",
        r#"{"look": {"exposure_bias_ev": 0.5, "grade": {"white_balance_kelvin": 6900}} }"#,
        &["F0003"],
        &[],
    ),
    c("render.get_forward_lite", r#"{}"#, &["F0003"], &[]),
    c("render.set_forward_lite", r#"{"tier": "auto"}"#, &["F0003"], &[]),
    c("render.get_output_dither", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_output_dither",
        r#"{"enabled": true}"#,
        &["F0003"],
        &[],
    ),
    c("render.get_star_flux", r#"{}"#, &["F0003"], &[]),
    c("render.set_star_flux", r#"{"enabled": true}"#, &["F0003"], &[]),
    c(
        "render.get_fog",
        r#"{"distances": [50.0, 175.0]}"#,
        &["F0003"],
        &[items("distances", 64)],
    ),
    c(
        "render.set_fog",
        r#"{"enabled": true, "mode": "linear", "start": 50.0, "end": 175.0}"#,
        &["F0003"],
        &[],
    ),
    c("render.get_underwater", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_underwater",
        r#"{"preset": "tropical", "tier": "auto"}"#,
        &["F0003"],
        &[],
    ),
    c("water.underwater_state", r#"{}"#, &["F0003"], &[]),
    c(
        "water.underwater_set_preset",
        r#"{"preset": "tropical", "clarity": 0.85}"#,
        &["F0003"],
        &[],
    ),
    c(
        "water.underwater_set_lens",
        r#"{"enabled": true, "rain_rate": 0.0}"#,
        &["F0003"],
        &[],
    ),
    c(
        "water.underwater_set_medium",
        r#"{"enabled": true, "line_width_px": 12.0}"#,
        &["F0003"],
        &[],
    ),
    c("terrain.tile_atlas", r#"{"at": [10.0, -20.0]}"#, &["F0003"], &[]),
    c("render.get_sun_shadow_range", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_sun_shadow_range",
        r#"{"range_m": 80}"#,
        &["F0003"],
        &[],
    ),
    c("render.get_csm_splits", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_csm_splits",
        r#"{"splits": [5, 15, 40, 100]}"#,
        &["F0003"],
        &[],
    ),
    c("render.get_ambient_tint", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_ambient_tint",
        r#"{"rgb": [1.0, 0.85, 0.7]}"#,
        &["F0003"],
        &[],
    ),
    c("render.get_ambient_color", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_ambient_color",
        r#"{"rgb": [0.0, 0.0, 1.0]}"#,
        &["F0003"],
        &[],
    ),
    c("render.material_quality", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_material_quality",
        r#"{"level": "low"}"#,
        &["F0003"],
        &[],
    ),
    c(
        "render.prewarm_material_quality",
        r#"{"levels": ["high", "low"]}"#,
        &["F0003"],
        &[],
    ),
    c("render.get_gi_mode", r#"{}"#, &["F0003"], &[]),
    c("level.get_baked_gi", r#"{}"#, &[], &[]),
    c("render.problems", r#"{}"#, &["F0003"], &[]),
    c("render.mesh_occluders", r#"{}"#, &["F0003"], &[]),
    c("render.emissive_lights", r#"{}"#, &["F0003"], &[]),
    c("render.set_gi_mode", r#"{"mode": "balanced"}"#, &["F0003"], &[]),
    c(
        "render.set_gi_occluders",
        r#"{"capsules": [{"a": [0, 0, 0], "b": [0, 2, 0], "radius": 0.5, "strength": 1}], "gizmos": false}"#,
        &["F0003"],
        &[items("capsules", 1024)],
    ),
    c("sim.counters", r#"{}"#, &["F0003"], &[]),
    c(
        "sim.check_framerate_independence",
        r#"{ "a": { "ticks": 120, "wall_secs": 2.0 }, "b": { "ticks": 119, "wall_secs": 2.0 }, "tolerance": 0.02 }"#,
        &[],
        &[],
    ),
    c("fog.status", r#"{}"#, &["F0003"], &[]),
    c(
        "fog.set_viewer",
        r#"{ "viewer": 2, "dry_run": true }"#,
        &["F0003"],
        &[],
    ),
    c("sim.host_status", r#"{}"#, &["F0003"], &[]),
    c(
        "sim.host_hold",
        r#"{ "held": true }"#,
        &["F0003", "sim_host_panicked", "sim_host_stopped"],
        &[],
    ),
    c(
        "sim.host_step",
        r#"{ "ticks": 60 }"#,
        &[
            "F0003",
            "sim_host_bad_ticks",
            "sim_host_not_manual",
            "sim_host_panicked",
            "sim_host_stopped",
        ],
        &[],
    ),
    c(
        "sim.tick_profile",
        r#"{ "count": 10 }"#,
        &["bad_count", "no_tick_profile"],
        &[],
    ),
    c("sim.ai_counters", r#"{}"#, &["no_ai_counters"], &[]),
    c(
        "sim.host_snapshot",
        r#"{ "include_bytes": false }"#,
        &[
            "F0003",
            "host_snapshot_bytes_disabled",
            "sim_host_busy",
            "sim_host_no_snapshots",
            "sim_host_panicked",
            "sim_host_snapshot_failed",
            "sim_host_snapshot_tick_passed",
            "sim_host_stopped",
        ],
        &[],
    ),
    c(
        "sim.host_restore",
        r#"{}"#,
        &[
            "F0003",
            "host_restore_disabled",
            "host_snapshot_none",
            "sim_host_busy",
            "sim_host_no_snapshots",
            "sim_host_panicked",
            "sim_host_restore_failed",
            "sim_host_stopped",
        ],
        &[],
    ),
    c("sim.bridge_settings", r#"{}"#, &["F0003"], &[]),
    c(
        "sim.set_bridge_settings",
        r#"{ "handedness": "left_handed_reflect_x", "teleport_distance": 10.0, "kind": "unit", "blend": "hold", "dry_run": true }"#,
        &[
            "F0003",
            "sim_bad_blend",
            "sim_bad_delay",
            "sim_bad_handedness",
            "sim_bad_teleport_distance",
            "sim_kind_unknown",
        ],
        &[],
    ),
    c("fog.texture_stats", r#"{}"#, &["F0003"], &[]),
    c(
        "fog.set_look",
        r#"{ "enabled": true, "dry_run": true }"#,
        &["F0003"],
        &[],
    ),
    c(
        "sim.det_debug_draw",
        r#"{ "what": ["grid", "contacts"] }"#,
        &["bad_what", "no_det_debug"],
        &[],
    ),
    heavy(
        "sim.grid_flow",
        r#"{ "goal": [100.0, 50.0], "profile": 0, "window": { "x0": 40, "z0": 40, "x1": 72, "z1": 72 } }"#,
        &[
            "grid_flow_bad_goal",
            "grid_flow_bad_profile",
            "grid_flow_bad_window",
            "grid_flow_goal_blocked",
            "no_det_flow",
        ],
        &[items("goal", 64)],
    ),
    c("anim.list", r#"{}"#, &[], &[]),
    c("anim.get_state", r#"{ "entity": 4294967310 }"#, &["F0003"], &[]),
    c(
        "anim.set_param",
        r#"{ "entity": 4294967310, "name": "Speed", "value": 6.0 }"#,
        &["F0003"],
        &[],
    ),
    c("anim.spring_list", r#"{}"#, &[], &[]),
    c(
        "anim.spring_set",
        r#"{ "entity": 4294967310, "chain": "ponytail", "stiffness": 0.4, "gravity_power": 4.0 }"#,
        &["F0003"],
        &[
            range("stiffness", 0.0, 1.0),
            range("damping", 0.0, 1.0),
            range("damping_ratio", 0.0, 100.0),
            range("stretch", 0.0, 0.9),
            items("gravity_dir", 3),
        ],
    ),
    c(
        "anim.spring_impulse",
        r#"{ "entity": 4294967310, "velocity": [0.0, -2.0, 0.0] }"#,
        &["F0003"],
        &[items("velocity", 3), items("center", 3)],
    ),
    c(
        "anim.spring_reset",
        r#"{ "entity": 4294967310 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "anim.spring_limits_get",
        r#"{ "entity": 4294967310, "chain": "ponytail", "joint": "tail_0" }"#,
        &["F0003"],
        &[],
    ),
    c(
        "anim.spring_limits_set",
        r#"{ "entity": 4294967310, "chain": "ponytail", "joint": "tail_0", "cone_half_angle": 0.6, "twist_min": -0.25, "twist_max": 0.25 }"#,
        &["F0003"],
        &[
            range("cone_half_angle", 0.0, std::f64::consts::PI),
            range("twist_min", -std::f64::consts::PI, std::f64::consts::PI),
            range("twist_max", -std::f64::consts::PI, std::f64::consts::PI),
        ],
    ),
    c(
        "anim.spring_bake_report",
        r#"{ "entity": 4294967310 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "anim.rig_attach",
        r#"{ "entity": 4294967310, "ron": "(format_version: 1, drivers: [])", "dry_run": true }"#,
        &["F0003"],
        &[items("morphs", 1024), bytes("ron", 16777216)],
    ),
    c("anim.rig_state", r#"{ "entity": 4294967310 }"#, &["F0003"], &[]),
    c(
        "anim.profile_check",
        r#"{ "entity": 4294967310, "profile": "vrm" }"#,
        &["F0003"],
        &[bytes("ron", 16777216)],
    ),
    c(
        "anim.gait_validate",
        r#"{ "path": "assets/units/walker.gait.ron" }"#,
        &["F0003"],
        &[bytes("text", 1048576)],
    ),
    c(
        "anim.morph_weights",
        r#"{ "entity": 4294967310 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "anim.set_morph_weights",
        r#"{ "entity": 4294967310, "weights": { "blink": 1.0, "0": 0.3 } }"#,
        &["F0003"],
        &[
            items("clamp", 2),
            items("weights", 4096),
            items("normalized_sets", 64),
        ],
    ),
    c("anim.gaze_get", r#"{ "entity": 4294967310 }"#, &["F0003"], &[]),
    c(
        "anim.gaze_set",
        r#"{ "entity": 4294967310, "target": [1.0, 1.7, -2.0] }"#,
        &["F0003"],
        &[],
    ),
    c(
        "anim.bind_pose_get",
        r#"{ "entity": 4294967310 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "anim.bind_pose_set",
        r#"{ "entity": 4294967310, "scale": 1.15, "bone_scales": { "calf_l": 1.1 } }"#,
        &["F0003"],
        &[],
    ),
    heavy(
        "anim.clip_report",
        r#"{ "entity": 4294967301, "compression": true }"#,
        &["F0003"],
        &[
            range(
                "position_tolerance",
                CLIP_REPORT_TOLERANCE_MIN,
                CLIP_REPORT_TOLERANCE_MAX,
            ),
            range(
                "rotation_tolerance",
                CLIP_REPORT_TOLERANCE_MIN,
                CLIP_REPORT_TOLERANCE_MAX,
            ),
            range(
                "scale_tolerance",
                CLIP_REPORT_TOLERANCE_MIN,
                CLIP_REPORT_TOLERANCE_MAX,
            ),
            range(
                "propagated_tolerance",
                CLIP_REPORT_TOLERANCE_MIN,
                CLIP_REPORT_TOLERANCE_MAX,
            ),
            bytes("clip", 1024),
        ],
    ),
    c(
        "anim.motion_match",
        r#"{ "entity": 4294967310, "speed": 1.5 }"#,
        &["F0003"],
        &[range("speed", -100.0, 100.0), items("trajectory", 64)],
    ),
    c(
        "anim.motion_match_set",
        r#"{ "entity": 4294967310, "stay_bias": -2.0, "require": ["walk"] }"#,
        &["F0003"],
        &[
            range("search_interval", 0.0, 60.0),
            range("stay_bias", -100.0, 100.0),
            range("loop_clip_bias", -100.0, 100.0),
            items("require", 32),
            items("forbid", 32),
            items("trajectory", 64),
        ],
    ),
    c(
        "anim.motion_match_database",
        r#"{ "entity": 4294967310 }"#,
        &["F0003"],
        &[],
    ),
    c("anim.motion_match_databases", r#"{}"#, &[], &[]),
    c(
        "anim.trail",
        r#"{ "entity": 4294967301, "bones": ["hand_l"], "from": 0, "to": 59 }"#,
        &["F0003"],
        &[items("bones", 64)],
    ),
    c(
        "anim.dynamics_list",
        r#"{ "entity": 4294967301 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "anim.dynamics_set_enabled",
        r#"{ "entity": 4294967301, "layer": "secondary", "enabled": false }"#,
        &["F0003"],
        &[],
    ),
    c(
        "anim.dynamics_bake",
        r#"{ "entity": 4294967301, "from": 0, "to": 60, "mode": "all_frames" }"#,
        &["F0003"],
        &[],
    ),
    c(
        "anim.mm_predict",
        r#"{ "entity": 4294967310 }"#,
        &["F0003"],
        &[items("times", 16)],
    ),
    c(
        "physics.raycast",
        r#"{ "origin": [0, 5, 0], "direction": [0, -1, 0], "max_distance": 100 }"#,
        &["F0003"],
        &[range("max_distance", 0.0, 1000000.0)],
    ),
    c(
        "physics.overlap",
        r#"{ "shape": { "kind": "sphere", "radius": 1.0 }, "position": [0, 0.5, 0] }"#,
        &["F0003"],
        &[],
    ),
    c(
        "physics.closest_point",
        r#"{ "point": [0, 2, 0] }"#,
        &["F0003"],
        &[],
    ),
    c("physics.stats", r#"{}"#, &["F0003"], &[]),
    // Step policy (ADR-14717): lockstep builds refuse even_split with F0011.
    c(
        "physics.settings",
        r#"{ "step_policy": { "even_split": { "max_step_ms": 20 } }, "max_substeps": 4 }"#,
        &["F0003", "F0011"],
        &[],
    ),
    c("physics.events", r#"{ "since_step": 0 }"#, &["F0003"], &[]),
    c("physics.sleep_events", r#"{ "since_step": 0 }"#, &["F0003"], &[]),
    c(
        "physics.body_mass",
        r#"{ "entity": 4294967296 }"#,
        &["F0003"],
        &[],
    ),
    // Typed physics world inspection (ADR-16908, book/agents/physics-typed-api.md).
    c(
        "physics.body_info",
        r#"{ "entity": 4294967296 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "physics.collider_info",
        r#"{ "entity": 4294967296 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "physics.contact_pairs",
        r#"{ "active_only": true, "limit": 64 }"#,
        &["F0003"],
        &[range("limit", 1.0, 4096.0)],
    ),
    // Convex decomposition: F0003 when the entity or its Collider is missing.
    heavy(
        "physics.convex_decompose",
        r#"{ "entity": 4294967296, "max_hulls": 8 }"#,
        &["F0003"],
        &[
            range("max_hulls", 1.0, 64.0),
            range("resolution", 8.0, 256.0),
            range("max_concavity", 0.0, 1.0),
            range("max_depth", 0.0, 16.0),
            range("max_hull_vertices", 0.0, 4096.0),
        ],
    ),
    c(
        "feel.compare",
        r#"{ "before": "feel/hover-accel.feelrec", "after": "feel/hover-accel.after.feelrec", "tolerance": "feel/hover-accel.feeltol.ron" }"#,
        &[
            "F0003",
            "feel_compare_invalid",
            "feel_io",
            "feel_recording_invalid",
            "feel_recording_version",
            "feel_tolerance_invalid",
            "feel_tolerance_version",
        ],
        &[],
    ),
    c(
        "feel.record",
        r#"{ "start": { "scenario": "hover-accel", "channels": ["speed", "yaw_rate"] } }"#,
        &[
            "feel_io",
            "feel_record_invalid",
            "feel_recorder_missing",
            "feel_recording_invalid",
        ],
        &[],
    ),
    c("physics.vehicles", r#"{ "entity": 4294967310 }"#, &["F0003"], &[]),
    c(
        "physics.vehicle_input",
        r#"{ "entity": 4294967310, "throttle": 1.0, "brake": 0.0, "steer": -0.5 }"#,
        &["F0003"],
        &[
            range("throttle", -1.0, 1.0),
            range("brake", 0.0, 1.0),
            range("steer", -1.0, 1.0),
        ],
    ),
    c(
        "physics.vehicle_reset",
        r#"{ "entity": 4294967310, "position": [0, 1, 0], "yaw": 0.0 }"#,
        &["F0003"],
        &[range("position", -1000000.0, 1000000.0)],
    ),
    c(
        "physics.vehicle_telemetry",
        r#"{ "entity": 4294967310 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "physics.vehicle_shift",
        r#"{ "entity": 4294967310, "gear": 2 }"#,
        &["F0003"],
        // No range on `gear`: the handler answers a bad one with `vehicle_invalid_gear`.
        &[],
    ),
    c(
        "physics.hovercraft",
        r#"{ "entity": 4294967310 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "physics.vehicle_config_check",
        r#"{ "ron": "(format_version: 1, name: \"car\", config: ())" }"#,
        &[],
        &[],
    ),
    c(
        "physics.vehicle_tire_curve",
        r#"{ "ron": "(format_version: 3, name: \"car\", config: (wheels: [(tire_model: Slip(()))]))", "wheel": 0, "points": 11 }"#,
        &["F0003"],
        &[
            range("load", 0.0, 1.0e9),
            range("max_slip_angle", 0.0, std::f64::consts::FRAC_PI_2),
            range("points", 2.0, 361.0),
        ],
    ),
    c(
        "physics.debug_draw",
        r#"{ "on": true, "kinds": ["contacts", "joints", "com", "aero"] }"#,
        &["F0003"],
        &[],
    ),
    c(
        "physics.record_start",
        r#"{ "channels": ["bodies", "contacts", "queries"], "source": "local", "cap_bytes": 268435456 }"#,
        &["F0003"],
        &[],
    ),
    c("physics.record_stop", r#"{}"#, &["F0003"], &[]),
    c("physics.recorder_status", r#"{}"#, &["F0003"], &[]),
    c(
        "physics.capture_seek",
        r#"{ "step": 120, "max_bodies": 16 }"#,
        &["F0003"],
        &[range("max_bodies", 0.0, 4096.0)],
    ),
    c(
        "physics.capture_query",
        r#"{ "step": 120, "entity": 4294967301 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "physics.capture_list_queries",
        r#"{ "kind": "ray", "hit": false }"#,
        &["F0003"],
        &[],
    ),
    c(
        "physics.capture_open",
        r#"{ "path": "capture.physrec" }"#,
        &["F0003"],
        &[],
    ),
    c(
        "physics.capture_save",
        r#"{ "path": "capture.physrec" }"#,
        &["F0003"],
        &[],
    ),
    c("physics.parented_bodies", r#"{}"#, &["F0003"], &[]),
    c(
        "physics.material_check",
        r#"{ "ron": "(format_version: 1, name: \"ice\", friction: 0.02)" }"#,
        &[],
        &[],
    ),
    c(
        "physics.material_register",
        r#"{ "ron": "(format_version: 1, name: \"ice\", friction: 0.02)" }"#,
        &[],
        &[],
    ),
    c(
        "physics.teleport",
        r#"{ "entity": 4294967296, "position": [0, 1, 0], "velocity": "clear" }"#,
        &["F0003"],
        &[range("position", -1000000.0, 1000000.0)],
    ),
    heavy("nav.get_mesh", r#"{}"#, &["F0003"], &[]),
    c(
        "nav.find_nearest",
        r#"{ "point": [1.2, 5.0, -3.0], "extents": [2, 2, 2] }"#,
        &["F0003"],
        &[range("extents", 0.0, 1000.0)],
    ),
    c(
        "nav.find_path",
        r#"{ "from": [-5, 0, -5], "to": [5, 0, 5] }"#,
        &["F0003"],
        &[],
    ),
    c(
        "nav.plan",
        r#"{ "from": [-5, 0, -5], "to": [5, 0, 5], "tunnel_pct": 75 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "nav.add_obstacle",
        r#"{ "min": [-0.5, -1, -4], "max": [0.5, 2, 4] }"#,
        &["F0003"],
        &[],
    ),
    c("nav.remove_obstacle", r#"{ "id": 0 }"#, &["F0003"], &[]),
    c("functest.list", r#"{}"#, &[], &[]),
    c("functest.run", r#"{ "filter": "smoke*" }"#, &[], &[]),
    c("functest.status", r#"{}"#, &[], &[]),
    c("functest.results", r#"{}"#, &[], &[]),
    c("functest.abort", r#"{}"#, &[], &[]),
    c(
        "functest.create",
        r#"{ "name": "door_opens", "body": "rust:my_game::DoorTest", "tags": ["doors"] }"#,
        &[],
        &[],
    ),
    c("functest.bless", r#"{ "test": "door_opens" }"#, &[], &[]),
    c("smartobject.list", r#"{}"#, &[], &[]),
    c(
        "smartobject.claim",
        r#"{ "slot": 4294967301, "agent": 4294967302 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "smartobject.release",
        r#"{ "slot": 4294967301, "agent": 4294967302 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "smartobject.search",
        r#"{ "region": { "center": [0, 0, 0], "radius": 20 }, "explain": true }"#,
        &[],
        &[],
    ),
    c(
        "smartobject.begin_use",
        r#"{ "handle": { "slot": 4294967301, "generation": 0 } }"#,
        &[],
        &[],
    ),
    c(
        "smartobject.set_enabled",
        r#"{ "entity": 4294967301, "enabled": false, "reason": "locked" }"#,
        &[],
        &[],
    ),
    c(
        "smartobject.tags",
        r#"{ "entity": 4294967301, "add": ["Activity.Sit"] }"#,
        &[],
        &[],
    ),
    c("smartobject.messages", r#"{ "last": 16 }"#, &[], &[]),
    c(
        "smartobject.set_definition",
        r#"{ "entity": 4294967301, "path": "props/chair.smartobject.ron" }"#,
        &[],
        &[],
    ),
    c(
        "statetree.compile",
        r#"{ "path": "ai/guard.statetree.ron" }"#,
        &["F0003"],
        &[],
    ),
    c(
        "statetree.control",
        r#"{ "entity": 4294967301, "op": "pause" }"#,
        &[],
        &[],
    ),
    c(
        "statetree.reload",
        r#"{ "entity": 4294967301, "path": "ai/guard.statetree.ron" }"#,
        &["F0003"],
        &[],
    ),
    c(
        "statetree.debug",
        r#"{ "entity": 4294967301, "disabled": ["Idle"] }"#,
        &[],
        &[],
    ),
    c(
        "logic.compile",
        r#"{ "path": "logic/gatehouse.logic.ron" }"#,
        &["F0003"],
        &[],
    ),
    c(
        "logic.control",
        r#"{ "entity": 4294967301, "op": "pause" }"#,
        &[],
        &[],
    ),
    c(
        "logic.emit",
        r#"{ "entity": 4294967301, "event": "trigger_enter" }"#,
        &[],
        &[],
    ),
    c(
        "logic.reload",
        r#"{ "entity": 4294967301, "path": "logic/gatehouse.logic.ron" }"#,
        &["F0003"],
        &[],
    ),
    c("logic.status", r#"{ "entity": 4294967301 }"#, &[], &[]),
    c("logic.list", r#"{ "defs": false }"#, &[], &[]),
    c(
        "logic.debug",
        r#"{ "entity": 4294967301, "pause_on_rule": ["open_door"] }"#,
        &[],
        &[],
    ),
    c("logic.world", r#"{ "board": "gatehouse" }"#, &[], &[]),
    c(
        "logic.world_set",
        r#"{ "board": "gatehouse", "key": "alarm", "value": true }"#,
        &[],
        &[],
    ),
    c("ai.query_list", r#"{}"#, &["ai_query_unavailable"], &[]),
    heavy(
        "ai.query_run",
        r#"{ "template": "flank_position", "owner": 4294967296, "params": { "radius": 8.0 }, "pick": "best", "limit": 10 }"#,
        &[
            "ai_query_unavailable",
            "sq_bad_param",
            "sq_item_type_mismatch",
            "sq_missing_system",
            "sq_no_navmesh",
            "sq_no_threshold",
            "sq_too_many_items",
            "sq_unknown_owner",
            "sq_unknown_template",
            "sq_unreadable",
        ],
        &[],
    ),
    c(
        "ai.query_submit",
        r#"{ "template": "flank_position", "owner": 4294967296 }"#,
        &[
            "ai_query_unavailable",
            "sq_bad_param",
            "sq_item_type_mismatch",
            "sq_no_threshold",
            "sq_unknown_owner",
            "sq_unknown_template",
            "sq_unreadable",
        ],
        &[],
    ),
    c(
        "ai.query_poll",
        r#"{ "request": 1 }"#,
        &[
            "ai_query_unavailable",
            "sq_bad_param",
            "sq_missing_system",
            "sq_no_navmesh",
            "sq_too_many_items",
            "sq_unknown_request",
        ],
        &[],
    ),
    c(
        "ai.query_abort",
        r#"{ "request": 1 }"#,
        &["ai_query_unavailable", "sq_bad_param", "sq_unknown_owner"],
        &[],
    ),
    c("ai.query_stats", r#"{}"#, &["ai_query_unavailable"], &[]),
    c(
        "ai.query_probe",
        r#"{ "entity": 4294967296 }"#,
        &[
            "F0003",
            "ai_query_unavailable",
            "sq_bad_param",
            "sq_missing_system",
            "sq_no_navmesh",
            "sq_too_many_items",
        ],
        &[],
    ),
    c(
        "ai.perception_get",
        r#"{ "entity": 4294967296 }"#,
        &["F0003", "ai_perception_unavailable"],
        &[],
    ),
    c(
        "ai.grass_sight",
        r#"{ "hide_distance_m": 4.0 }"#,
        &["ai_perception_unavailable"],
        &[range("hide_distance_m", 0.0, 1000.0)],
    ),
    c(
        "ai.attitude_set",
        r#"{ "from": 0, "to": 1, "attitude": "neutral", "symmetric": true }"#,
        &["ai_perception_unavailable"],
        &[],
    ),
    c("ai.utility_list", r#"{}"#, &["ai_utility_unavailable"], &[]),
    c(
        "ai.utility_explain",
        r#"{ "entity": 4294967296 }"#,
        &["F0003", "ai_utility_unavailable"],
        &[],
    ),
    c(
        "ai.goap_plan",
        r#"{ "entity": 4294967296 }"#,
        &["F0003", "ai_goap_unavailable"],
        &[],
    ),
    c(
        "ai.goap_validate",
        r#"{ "path": "assets/ai/woodcutter.goap.ron" }"#,
        &["F0003"],
        &[],
    ),
    c(
        "ai.squads",
        r#"{ "squad": 4294967296 }"#,
        &["F0003", "ai_squads_unavailable"],
        &[],
    ),
    c(
        "ai.squad_set",
        r#"{ "create": true, "name": "alpha", "roles": [ { "name": "flanker", "capacity": 2 } ], "add": [ 4294967296 ] }"#,
        &["F0003", "ai_squads_unavailable"],
        &[items("add", 4096), items("remove", 4096), items("roles", 256)],
    ),
    c(
        "ai.tick_budget_get",
        r#"{ "entity": 4294967296 }"#,
        &["F0003", "ai_tick_budget_unavailable"],
        &[],
    ),
    c(
        "ai.tick_budget_set",
        r#"{ "enabled": true, "max_trees_per_step": 10, "tiers": [ { "max_distance": 30.0, "cadence_steps": 1 }, { "cadence_steps": 16 } ] }"#,
        &["F0003", "ai_tick_budget_unavailable"],
        &[items("tiers", 64)],
    ),
    c("ai.query_impls", r#"{}"#, &["ai_query_unavailable"], &[]),
    c(
        "ai.formation_get",
        r#"{ "squad": 1 }"#,
        &["ai_squads_unavailable", "unknown_squad"],
        &[],
    ),
    c(
        "ai.formation_set",
        r#"{ "squad": 1, "shape": "line" }"#,
        &[
            "ai_squads_unavailable",
            "invalid_asset",
            "unknown_shape",
            "unknown_squad",
        ],
        &[bytes("asset", 4096), bytes("shape", 64)],
    ),
    // Wingman plans and mode-bot orders, stateless (ADR-12576). No range limits: the handler answers
    // `bad_params` with the field named.
    c(
        "ai.wingman_plan",
        r#"{ "world": { "units": [ { "id": 1, "team": 1, "pos": [0.0, 0.0, 0.0], "is_commander": true }, { "id": 2, "team": 1, "pos": [4.0, 0.0, -12.0] }, { "id": 3, "team": 1, "pos": [-4.0, 0.0, -12.0] } ] }, "command": { "kind": "follow", "leader": 1, "formation": "wedge" }, "units": [2, 3] }"#,
        &["bad_params", "unknown_command"],
        &[],
    ),
    c(
        "ai.mode_orders",
        r#"{ "mode": "koth", "bots": [ { "id": 1, "team": 1, "pos": [0.0, 0.0, 0.0] }, { "id": 2, "team": 2, "pos": [60.0, 0.0, 0.0] } ], "hill": { "min": [25.0, -2.0, -5.0], "max": [35.0, 4.0, 5.0] } }"#,
        &["bad_params"],
        &[],
    ),
    c("nav.region_status", r#"{}"#, &["F0003"], &[]),
    c("nav.area_table", r#"{}"#, &[], &[]),
    c(
        "nav.set_area_table",
        r#"{ "areas": [ { "area": 3, "cost": 4.0, "name": "mud" } ] }"#,
        &[],
        &[items("areas", 256)],
    ),
    heavy(
        "nav.region_rebuild",
        r#"{ "min": [-1, 0, -1], "max": [1, 2, 1] }"#,
        &["F0003"],
        &[],
    ),
    c("nav.stream_status", r#"{}"#, &["F0003"], &[]),
    heavy("nav.stream_begin", r#"{}"#, &["F0003"], &[]),
    c(
        "nav.stream_cook_cell",
        r#"{ "min": [-1, 0, -1], "max": [1, 0, 1] }"#,
        &["F0003"],
        &[],
    ),
    heavy(
        "nav.stream_load_cell",
        r#"{ "cell": 1, "blob": "00" }"#,
        &["F0003"],
        &[],
    ),
    heavy("nav.stream_unload_cell", r#"{ "cell": 1 }"#, &["F0003"], &[]),
    c(
        "nav.stream_find_path",
        r#"{ "start": [-3, 0, 0], "end": [3, 0, 0] }"#,
        &["F0003"],
        &[],
    ),
    c("nav.det_agents", r#"{}"#, &["F0003"], &[]),
    c(
        "nav.det_cell_search",
        r#"{ "width": 8, "height": 4, "from": [0, 0], "goal": [7, 0], "budget": 64 }"#,
        &[
            "det_search_bad_budget",
            "det_search_bad_cell",
            "det_search_bad_link",
            "det_search_bad_resume",
            "det_search_bad_size",
        ],
        &[],
    ),
    c(
        "nav.det_tunnel_layer",
        r#"{ "width": 12, "height": 8, "triangles": [{ "verts": [[-1500, 0, -500], [-1500, 0, 500], [-500, -400, -500]], "passage": 1 }, { "verts": [[-1500, 0, 500], [-500, -400, 500], [-500, -400, -500]], "passage": 1 }, { "verts": [[-500, -400, -500], [-500, -400, 500], [500, 0, -500]], "passage": 2 }, { "verts": [[-500, -400, 500], [500, 0, 500], [500, 0, -500]], "passage": 2 }] }"#,
        &[
            "det_tunnel_bad_config",
            "det_tunnel_bad_query",
            "det_tunnel_bad_size",
            "det_tunnel_bad_triangle",
        ],
        &[],
    ),
    c("nav.area_status", r#"{}"#, &["F0003"], &[]),
    heavy(
        "nav.set_area_cost",
        r#"{ "area": 2, "cost": 3.0 }"#,
        &["F0003"],
        &[range("area", 0.0, 63.0)],
    ),
    heavy(
        "nav.add_area_volume",
        r#"{ "shape": "box", "min": [-1, -1, -1], "max": [1, 1, 1], "area": 2 }"#,
        &["F0003"],
        &[range("area", 0.0, 63.0)],
    ),
    heavy("nav.remove_area_volume", r#"{ "id": 0 }"#, &["F0003"], &[]),
    heavy(
        "nav.crowd_set_filter",
        r#"{ "id": 0, "filter": { "exclude_areas": [2] } }"#,
        &["F0003"],
        &[],
    ),
    heavy(
        "nav.lanes_set",
        r#"{ "lanes": [{ "points": [[0, 0, 0], [4, 0, 0]] }] }"#,
        &[],
        &[],
    ),
    c("nav.lanes_status", r#"{}"#, &["F0003"], &[]),
    c("nav.lane_route", r#"{ "from": 0, "to": 0 }"#, &["F0003"], &[]),
    c("nav.lane_nearest", r#"{ "point": [1, 0, 0] }"#, &["F0003"], &[]),
    c("nav.lane_check", r#"{}"#, &["F0003"], &[]),
    heavy(
        "nav.lane_set_enabled",
        r#"{ "user_id": 1, "enabled": false }"#,
        &["F0003"],
        &[],
    ),
    heavy(
        "nav.lane_add_agent",
        r#"{ "lane": 0, "distance": 1 }"#,
        &["F0003"],
        &[],
    ),
    heavy("nav.lane_remove_agent", r#"{ "id": 0 }"#, &["F0003"], &[]),
    heavy(
        "nav.lane_set_destination",
        r#"{ "id": 0, "lane": 0 }"#,
        &["F0003"],
        &[],
    ),
    heavy("nav.lane_step", r#"{ "steps": 1 }"#, &["F0003"], &[]),
    c("nav.lane_agents", r#"{}"#, &["F0003"], &[]),
    c("nav.tile_cache_status", r#"{}"#, &["F0003"], &[]),
    heavy(
        "nav.tile_cache_add_obstacle",
        r#"{ "shape": "cylinder", "base": [2, 0, 1], "radius": 0.6, "height": 1.8 }"#,
        &["F0003"],
        &[range("radius", 0.0, 1000.0), range("height", 0.0, 1000.0)],
    ),
    heavy(
        "nav.tile_cache_remove_obstacle",
        r#"{ "id": 0 }"#,
        &["F0003"],
        &[],
    ),
    c("nav.crowd_status", r#"{}"#, &["F0003"], &[]),
    c(
        "nav.crowd_add_agent",
        r#"{ "position": [-3, 0, 0], "radius": 0.35 }"#,
        &["F0003"],
        &[range("radius", 0.0, 100.0), range("height", 0.0, 100.0)],
    ),
    c(
        "nav.crowd_set_target",
        r#"{ "id": 0, "target": [3, 0, 0] }"#,
        &["F0003"],
        &[],
    ),
    heavy(
        "nav.crowd_step",
        r#"{ "steps": 60 }"#,
        &["F0003"],
        &[range("steps", 1.0, 3600.0)],
    ),
    c("nav.links", r#"{}"#, &["F0003"], &[]),
    c(
        "nav.set_links",
        r#"{ "links": [ { "from": [-1.5, 0, 0], "to": [1.5, 0, 0], "kind": "jump", "user_id": 5 } ] }"#,
        &["F0003"],
        &[items("links", 65_536)],
    ),
    c(
        "nav.set_link_enabled",
        r#"{ "user_id": 5, "enabled": false }"#,
        &["F0003"],
        &[],
    ),
    heavy(
        "nav.generate_links",
        r#"{ "max_drop": 3, "max_jump_gap": 2, "apply": false }"#,
        &["F0003"],
        &[
            range("max_drop", 0.0, 1000.0),
            range("max_jump_gap", 0.0, 1000.0),
            range("max_jump_up", 0.0, 1000.0),
            range("spacing", 0.0, 1000.0),
            range("radius", 0.0, 1000.0),
        ],
    ),
    heavy(
        "nav.tile_cache_move_obstacle",
        r#"{ "id": 0, "shape": "oriented_box", "center": [2, 0.5, 1], "half_extents": [0.5, 0.5, 0.3], "yaw": 0.6 }"#,
        &["F0003"],
        &[],
    ),
    heavy(
        "nav.crowd_set_link_queue",
        r#"{ "exclusive": true, "timeout_steps": 120 }"#,
        &["F0003"],
        &[],
    ),
    c("nav.crowd_link_queues", r#"{}"#, &["F0003"], &[]),
    heavy(
        "nav.lanes_from_splines",
        r#"{ "width": 7, "lanes_each_way": 1, "join_distance": 1, "apply": false }"#,
        &[],
        &[range("width", 0.0, 1000.0), range("max_error", 0.0, 1000.0)],
    ),
    heavy(
        "nav.cook_triangle_areas",
        r#"{ "triangles": [[[-8, 0, -8], [8, 0, -8], [8, 0, 8]], [[-8, 0, -8], [8, 0, 8], [-8, 0, 8]]], "areas": [3, 0] }"#,
        &["F0003"],
        &[items("triangles", 1_048_576)],
    ),
    heavy(
        "nav.set_link_files",
        r#"{ "links": ["levels/a.navlinks.ron"], "lanes": [] }"#,
        &["F0003"],
        &[],
    ),
    c("nav.authored_links_status", r#"{}"#, &["F0003"], &[]),
    c("nav.link_traversals", r#"{}"#, &["F0003"], &[]),
    c(
        "nav.crowd_set_link_arcs",
        r#"{ "enabled": true, "gravity": 9.81, "max_jump_speed": 6, "apex_clearance": 0.5 }"#,
        &["F0003"],
        &[],
    ),
    c("nav.tile_links", r#"{}"#, &["F0003"], &[]),
    heavy(
        "nav.tile_cache_grow",
        r#"{ "min": [-20, 0, -20], "max": [20, 0, 20], "update": true }"#,
        &["F0003"],
        &[],
    ),
    c(
        "sprite.list",
        r#"{ "limit": 500 }"#,
        &[],
        &[range("limit", 0.0, 10000.0)],
    ),
    c("sprite.get", r#"{ "entity": 4294967301 }"#, &["F0003"], &[]),
    c("tilemap.list", r#"{}"#, &[], &[]),
    c(
        "tilemap.get_tile",
        r#"{ "x": 3, "y": 7, "layer": "ground" }"#,
        &["F0003"],
        &[range("x", 0.0, 4294967295.0), range("y", 0.0, 4294967295.0)],
    ),
    c("view2d.get", r#"{}"#, &["F0003"], &[]),
    c(
        "tilemap.set_tile",
        r#"{ "layer": "ground", "x": 3, "y": 7, "gid": 5, "flip": { "x": true } }"#,
        &[
            "F0003",
            "tile_bad_gid",
            "tile_bad_params",
            "tile_not_tile_layer",
            "tile_outside_map",
        ],
        &[range("x", 0.0, 4294967295.0), range("y", 0.0, 4294967295.0)],
    ),
    c(
        "tilemap.autotile_register",
        r#"{ "name": "walls", "ron": "(version: 1, tileset: \"t\", terrains: [(name: \"wall\", layout: Edge16([0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]))])" }"#,
        &["F0003", "tile_bad_params", "tile_bad_rules"],
        &[
            bytes("name", 256),
            bytes("ron", crate::method_limits::MAX_RULES_BYTES),
        ],
    ),
    c("tilemap.autotile_list", r#"{}"#, &[], &[]),
    c(
        "tilemap.paint",
        r#"{ "layer": "ground", "rules": "walls", "terrain": "wall", "rect": [0, 4, 9, 4] }"#,
        &[
            "F0003",
            "tile_bad_params",
            "tile_bind_failed",
            "tile_not_tile_layer",
            "tile_outside_map",
            "tile_too_many_cells",
            "tile_unknown_rules",
            "tile_unknown_terrain",
        ],
        &[items("cells", crate::method_limits::MAX_PAINT_CELLS as usize)],
    ),
    c(
        "tilemap.autotile",
        r#"{ "layer": "ground", "rules": "walls" }"#,
        &[
            "F0003",
            "tile_bad_params",
            "tile_bind_failed",
            "tile_not_tile_layer",
            "tile_unknown_rules",
        ],
        &[],
    ),
    c(
        "tilemap.stamp_copy",
        r#"{ "layer": "ground", "rect": [0, 0, 3, 2] }"#,
        &[
            "F0003",
            "tile_bad_params",
            "tile_bad_stamp",
            "tile_not_tile_layer",
            "tile_outside_map",
        ],
        &[items("rect", 4)],
    ),
    c(
        "tilemap.stamp_paste",
        r#"{ "layer": "ground", "x": 2, "y": 1, "stamp": { "width": 2, "height": 1, "cells": [1, 2] }, "op": "rotate_cw" }"#,
        &[
            "F0003",
            "tile_bad_gid",
            "tile_bad_params",
            "tile_bad_stamp",
            "tile_not_tile_layer",
            "tile_too_many_cells",
        ],
        &[items("ops", 16)],
    ),
    // Import reports: Aseprite and LDtk (book/agents/import-report.md, ADR-3358).
    c(
        "import.report",
        r#"{ "path": "assets/sprites/hero.aseprite" }"#,
        &[
            "F0016",
            "import_bad_path",
            "import_no_report",
            "import_report_invalid",
        ],
        &[bytes("path", 4096)],
    ),
    c("debug.gizmos", r#"{}"#, &["F0003"], &[]),
    c("quick.draw_list", r#"{}"#, &["F0003"], &[]),
    c("quick.draw2d_stats", r#"{}"#, &["F0003"], &[]),
    c(
        "debug.set_gizmos",
        r#"{ "group": "physics", "enabled": true, "on_top": true }"#,
        &["F0003"],
        &[range("line_width", 0.0, 64.0), range("depth_bias", -1.0, 1.0)],
    ),
    c("material.graph_get", r#"{ "name": "paint" }"#, &["F0003"], &[]),
    c(
        "material.graph_set",
        r#"{ "name": "paint", "nodes": { "vcol": "VertexColor", "rgb": { "Swizzle": { "input": "vcol", "channels": "rgb" } }, "base": { "Mul": ["tint", "rgb"] } }, "output": { "base_color": "base" } }"#,
        &["F0003"],
        &[bytes("ron", 16777216)],
    ),
    heavy(
        "material.compile",
        r#"{ "name": "paint", "include_wgsl": false }"#,
        &["F0003"],
        &[],
    ),
    c("material.shading", r#"{ "entity": 4294967301 }"#, &["F0003"], &[]),
    c(
        "material.vertex_ao",
        r#"{ "entity": 4294967301 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "material.set_vertex_ao",
        r#"{ "entity": 4294967301, "enabled": true }"#,
        &["F0003"],
        &[],
    ),
    c("material.detail", r#"{ "entity": 4294967301 }"#, &["F0003"], &[]),
    c(
        "material.set_detail",
        r#"{ "entity": 4294967301, "mode": "world_xz", "origin": [-2.0, -2.0], "fade_start": 10.0, "fade_end": 30.0 }"#,
        &["F0003"],
        &[],
    ),
    c("terrain.detail", r#"{}"#, &["F0003"], &[]),
    c(
        "terrain.set_detail",
        r#"{ "fade_start": 12.0, "fade_end": 80.0, "triplanar_slope": 0.9 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "material.thin_film",
        r#"{ "entity": 4294967301 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "material.rough_transmission",
        r#"{ "entity": 4294967301 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "material.set_rough_transmission",
        r#"{ "entity": 4294967301, "roughness": 0.4 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "material.get_weathering",
        r#"{ "entity": 4294967301 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "material.real_size",
        r#"{ "entity": 4294967301 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "material.set_real_size",
        r#"{ "entity": 4294967301, "real_size_mm": [500.0, 500.0] }"#,
        &["F0003"],
        &[],
    ),
    c(
        "material.set_weathering",
        r#"{ "entity": 4294967301, "wear": 0.6, "dirt": 0.3 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "material.set_thin_film",
        r#"{ "entity": 4294967301, "factor": 1.0, "thickness_max": 520.0 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "material.subsurface",
        r#"{ "entity": 4294967301 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "material.set_subsurface",
        r#"{ "entity": 4294967301, "profile": "skin", "tint": [1.0, 0.95, 0.9] }"#,
        &["F0003"],
        &[],
    ),
    c("render.subsurface", r#"{}"#, &[], &[]),
    c(
        "render.set_subsurface",
        r#"{ "enabled": false }"#,
        &["F0003"],
        &[],
    ),
    c("render.oit", r#"{}"#, &[], &[]),
    c("render.set_oit", r#"{ "enabled": false }"#, &["F0003"], &[]),
    c(
        "material.set_shading",
        r#"{ "entity": 4294967301, "skin": { "scatter_scale": 2.0, "transmission": 0.6 } }"#,
        &["F0003"],
        &[],
    ),
    c("terrain.scatter", r#"{}"#, &["F0003"], &[]),
    c(
        "terrain.set_scatter",
        r#"{ "class": "gravel", "class_enabled": false }"#,
        &["F0003"],
        &[bytes("class", 256)],
    ),
    c(
        "render.set_contact_shadows",
        r#"{ "enabled": false }"#,
        &["F0003"],
        &[],
    ),
    c(
        "render.set_mesh_blend",
        r#"{ "enabled": false }"#,
        &["F0003"],
        &[],
    ),
    c(
        "render.set_translucent_shadows",
        r#"{ "cascades": 0, "local": false }"#,
        &["F0003"],
        &[range("cascades", 0.0, 4.0)],
    ),
    c(
        "render.set_reflection_occlusion",
        r#"{ "enabled": false }"#,
        &["F0003"],
        &[],
    ),
    c(
        "render.set_bent_normals",
        r#"{ "enabled": false }"#,
        &["F0003"],
        &[],
    ),
    c(
        "render.set_near_sun_shadow",
        r#"{ "tile": 2048 }"#,
        &["F0003"],
        &[range("tile", 0.0, 8192.0)],
    ),
    c(
        "render.set_studio_environment",
        r#"{ "kind": "gradient", "zenith": [2400.0, 4200.0, 8000.0], "horizon": [2600.0, 2800.0, 3000.0], "ground": [600.0, 600.0, 600.0] }"#,
        &["F0003"],
        &[range("falloff", 0.05, 16.0), range("yaw", -6.3, 6.3)],
    ),
    c("render.get_studio_environment", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_environment_ground",
        r#"{ "height": 0.0, "albedo": [0.18, 0.18, 0.18] }"#,
        &["F0003"],
        &[],
    ),
    c(
        "render.set_studio_background",
        r#"{ "kind": "solid", "color": [40.0, 40.0, 40.0] }"#,
        &["F0003"],
        &[range("falloff", 0.05, 16.0)],
    ),
    c("render.get_debug_view", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_debug_view",
        r#"{ "mode": "image_light" }"#,
        &["F0003"],
        &[],
    ),
    c("render.view_mode", r#"{"mode":"scatter_lod"}"#, &["F0003"], &[]),
    c("render.get_matcap", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_matcap",
        r#"{ "enabled": true, "preset": "clay" }"#,
        &["F0003"],
        &[],
    ),
    c("render.lights", r#"{}"#, &["F0003"], &[]),
    c(
        "render.place_local_capture",
        r#"{ "id": 1, "center": [0.0, 1.0, 0.0], "half_extent": [3.0, 2.0, 3.0] }"#,
        &["F0003"],
        &[range("weight", 0.0, 1.0)],
    ),
    c("render.bake_local_capture", r#"{ "id": 1 }"#, &["F0003"], &[]),
    c("render.list_local_captures", r#"{}"#, &["F0003"], &[]),
    c("render.remove_local_capture", r#"{ "id": 1 }"#, &["F0003"], &[]),
    c(
        "terrain.stroke",
        r#"{ "mode": "raise", "center": [120.0, -40.0], "radius": 12.0, "strength": 4.0, "falloff": "smooth" }"#,
        &[
            "F0003",
            "edit_layer_hidden",
            "edit_layer_locked",
            "edit_layer_not_found",
            "edit_layer_owned",
        ],
        &[
            range("hardness", 0.0, 1.0),
            range("radius", 0.0, 4096.0),
            range("width", 0.0, 4096.0),
            range("length", 0.0, 4096.0),
            items("path", 256),
            range("path", -1000000.0, 1000000.0),
            range("center", -1000000.0, 1000000.0),
            range("to", -1000000.0, 1000000.0),
        ],
    ),
    c(
        "world.pick",
        r#"{ "origin": [0, 50, 0], "direction": [0, -1, 0], "layers": [0, 1] }"#,
        &[],
        &[
            items("skip", 1024),
            items("layers", 256),
            range("origin", -1000000.0, 1000000.0),
            range("point", -1000000.0, 1000000.0),
            range("screen", -1000000.0, 1000000.0),
            // Inclusive range: 0 is not a length (`d > 0` in the handler). The minimum is the
            // smallest positive f64 so every length the handler accepts still passes.
            range("max_distance", f64::MIN_POSITIVE, 1000000.0),
        ],
    ),
    c("terrain.holes", r#"{}"#, &["F0003"], &[]),
    c(
        "terrain.set_holes",
        r#"{ "segments": [{ "from": [-142.8, -286.0], "to": [-170.0, -256.0], "width_m": 20.0 }] }"#,
        &["F0003"],
        &[items("shapes", 64), items("segments", 64)],
    ),
    c(
        "terrain.set_underside",
        r#"{ "shapes": [{ "rect": { "center": [0.0, 0.0], "half_extents": [14.0, 14.0], "rotation_radians": 0.0 } }] }"#,
        &["F0003"],
        &[items("shapes", 64)],
    ),
    c(
        "terrain.load_holes",
        r#"{ "path": "maps/switchbacks.level.ron" }"#,
        &["F0003"],
        &[bytes("ron", 16777216)],
    ),
    c(
        "terrain.raycast",
        r#"{ "origin": [0, 80, 0], "direction": [0, -1, 0] }"#,
        &["F0003"],
        &[
            range("origin", -1000000.0, 1000000.0),
            range("max_distance", 0.0, 100000.0),
        ],
    ),
    c("terrain.vt", r#"{}"#, &["F0003"], &[]),
    c(
        "terrain.set_vt",
        r#"{ "enabled": true, "settings": { "cache": "relief" } }"#,
        &["F0003"],
        &[],
    ),
    c("players.list", r#"{}"#, &["F0003"], &[]),
    c(
        "players.get",
        r#"{ "index": 0 }"#,
        &["F0003"],
        &[range("index", 0.0, 255.0)],
    ),
    c(
        "scene.possess",
        r#"{ "controller": 4294967297, "entity": 4294967304 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "save.save",
        r#"{ "slot": "Chapter1" }"#,
        &["F0003"],
        &[bytes("slot", 128)],
    ),
    c(
        "save.load",
        r#"{ "slot": "Chapter1" }"#,
        &["F0003"],
        &[bytes("slot", 128)],
    ),
    c("save.list_slots", r#"{}"#, &["F0003"], &[]),
    c("save.quick_save", r#"{}"#, &["F0003"], &[]),
    c("save.quick_load", r#"{}"#, &["F0003"], &[]),
    c(
        "save.delete",
        r#"{ "slot": "Chapter1" }"#,
        &["F0003"],
        &[bytes("slot", 128)],
    ),
    c("save.status", r#"{}"#, &["F0003"], &[]),
    c(
        "character.move_to",
        r#"{ "entity": 4294967304, "x": 4.0, "y": 0.0, "z": -3.0, "accept_radius": 0.5 }"#,
        &["F0003"],
        &[range("accept_radius", 0.0, 1000.0)],
    ),
    c(
        "save.inspect",
        r#"{ "slot": "Chapter1" }"#,
        &["F0003"],
        &[bytes("slot", 128)],
    ),
    c("audio.list_emitters", r#"{}"#, &["F0013"], &[]),
    c(
        "audio.set_emitter",
        r#"{ "entity": 4294967301, "sound": "rain", "volume_db": -6, "max_distance": 25 }"#,
        &["F0003", "F0013"],
        &[
            range("volume_db", -100.0, 24.0),
            range("min_distance", 0.0, 100000.0),
            range("max_distance", 0.001, 100000.0),
            range("spatial_blend", 0.0, 1.0),
            range("doppler_factor", 0.0, 10.0),
            range("cone_inner_degrees", 0.0, 360.0),
            range("cone_outer_degrees", 0.0, 360.0),
            range("cone_outer_gain", 0.0, 1.0),
            range("priority", -1000000.0, 1000000.0),
        ],
    ),
    c("audio.list_zones", r#"{}"#, &["F0013"], &[]),
    c(
        "audio.set_zone",
        r#"{ "entity": 4294967310, "preset": "tube", "shape": { "kind": "capsule", "radius": 3.0, "half_length": 100.0 }, "portals": [{ "position": [0.0, 100.0, 0.0], "radius": 5.0 }] }"#,
        &["F0003", "F0013"],
        &[
            range("wet_db", -80.0, 12.0),
            range("decay", 0.0, 1.0),
            range("damping", 0.0, 1.0),
            range("stereo_width", 0.0, 1.0),
            range("distance_scale", 0.1, 10.0),
            range("blend_distance", 0.0, 10000.0),
            range("priority", -1000.0, 1000.0),
            items("portals", 64),
        ],
    ),
    c(
        "audio.probe_zones",
        r#"{ "listener": [100, 1.7, 0], "emitter": [70, -10, 0], "max_distance": 400 }"#,
        &["F0013"],
        &[
            range("min_distance", 0.0, 100000.0),
            range("max_distance", 0.001, 100000.0),
        ],
    ),
    c("audio.acoustics_info", r#"{}"#, &["F0013"], &[]),
    c(
        "audio.acoustics_set",
        r#"{ "tier": "desktop", "primitives": [{ "kind": "ground", "material": "earth" }, { "kind": "sphere", "center": [0, 1, 2.5], "radius": 1.5, "material": "rock" }] }"#,
        &["F0013"],
        &[
            range("queries_per_frame", 0.0, 100000.0),
            range("room_rays_per_frame", 0.0, 4096.0),
            items("primitives", 512),
        ],
    ),
    c(
        "audio.acoustics_probe",
        r#"{ "listener": [0, 1.7, 5], "line": [[-30, 0.2, 0], [30, 0.2, 0]], "primitives": [{ "kind": "sphere", "center": [0, 1, 2.5], "radius": 1.5 }] }"#,
        &["F0013"],
        &[
            range("max_distance", 0.001, 100000.0),
            items("line", 4096),
            items("area", 1024),
            items("primitives", 512),
        ],
    ),
    c(
        "audio.set_extended_source",
        r#"{ "entity": 4294967310, "line": [[-30, 0.2, 0], [0, 0.2, 1], [30, 0.2, 0]] }"#,
        &["F0003", "F0013"],
        &[
            range("reference_m", 0.01, 1000.0),
            range("variation_db", 0.0, 24.0),
            range("variation_cell_m", 0.1, 1000.0),
            range("seed", 0.0, 4294967295.0),
            items("line", 4096),
            items("area", 1024),
        ],
    ),
    c("loop.get", r#"{}"#, &[], &[]),
    c(
        "loop.set",
        r#"{ "mode": "run_frames", "frames": 120 }"#,
        &[],
        &[
            range("max_substeps", 1.0, regia_app::MAX_SUBSTEPS_LIMIT as f64),
            range(
                "max_fps",
                regia_app::MIN_PACING_FPS as f64,
                regia_app::MAX_PACING_FPS as f64,
            ),
            range("fixed_hz", 1.0, regia_app::MAX_FIXED_HZ),
            range(
                "throttled_fps",
                regia_app::MIN_THROTTLED_FPS as f64,
                regia_app::MAX_THROTTLED_FPS as f64,
            ),
        ],
    ),
    c("quit.request", r#"{}"#, &[], &[]),
    c("coroutines.list", r#"{}"#, &["F0003"], &[]),
    heavy(
        "replay.load",
        r#"{ "path": "saved/replays/1760000000000-ironreach-tdm.matchreplay" }"#,
        &[],
        &[],
    ),
    c(
        "replay.seek",
        r#"{ "tick": 600 }"#,
        &["F0003"],
        &[range("tick", 0.0, 4294967295.0)],
    ),
    heavy(
        "replay.step",
        r#"{ "ticks": 60 }"#,
        &["F0003"],
        &[range("ticks", 0.0, 4294967295.0)],
    ),
    c(
        "replay.play",
        r#"{ "from_tick": 4280, "speed": 0.25, "start": "render_out" }"#,
        &["F0003"],
        &[
            range("from_tick", 0.0, 4294967295.0),
            range("speed", 0.001, 64.0),
            range("max_gap_ticks", 1.0, 600.0),
        ],
    ),
    c("replay.pause", r#"{}"#, &["F0003"], &[]),
    c(
        "moments.list",
        r#"{ "kind": "kill", "limit": 20 }"#,
        &["F0003"],
        &[
            range("entity", 0.0, 4294967295.0),
            range("attacker", 0.0, 4294967295.0),
            range("victim", 0.0, 4294967295.0),
            range("fight", 0.0, 4294967295.0),
            range("round", 0.0, 4294967295.0),
            range("min_importance", 0.0, 4294967295.0),
        ],
    ),
    c("moments.get", r#"{ "index": 0 }"#, &["F0003"], &[]),
    c("state.list", r#"{}"#, &[], &[]),
    c("state.get", r#"{ "state": "GameFlow" }"#, &["F0003"], &[]),
    c(
        "state.set",
        r#"{ "state": "GameFlow", "value": "Paused" }"#,
        &["F0003"],
        &[],
    ),
    c(
        "vfx.spawn_decal",
        r#"{ "position": [1.0, 0.0, 2.0], "normal": [0, 1, 0], "prefab": "scorch" }"#,
        &["F0016"],
        &[
            range("lifetime", 0.0, 3600.0),
            range("position", -1000000.0, 1000000.0),
        ],
    ),
    c(
        "vfx.place_rut",
        r#"{ "points": [[-4, 0, 2], [0, 0, -2], [4, 0, 2]], "curve": true }"#,
        &["F0016"],
        &[
            items("points", 256),
            range("points", -100000.0, 100000.0),
            range("half_width", 0.0, 50.0),
            range("half_depth", 0.0, 50.0),
        ],
    ),
    c("vfx.decal_budget", r#"{}"#, &["F0016"], &[]),
    c("vfx.get_look", r#"{}"#, &["F0016"], &[]),
    c(
        "vfx.set_look",
        r#"{ "heat_haze": false, "fire_light_scale": 2.5 }"#,
        &["F0016"],
        &[range("haze_scale", 0.0, 4.0), range("fire_light_scale", 0.0, 8.0)],
    ),
    c("vfx.medium", r#"{}"#, &["F0016"], &[]),
    c("vfx.hover_washes", r#"{}"#, &[], &[]),
    c(
        "vfx.set_hover_wash",
        r#"{ "entity": 4294967321, "footprint_radius": 3.0, "height": 3.0, "ground": [1.0, 0.0, 2.0] }"#,
        &["F0003"],
        &[range("footprint_radius", 0.1, 50.0)],
    ),
    c(
        "vfx.hit",
        r#"{ "position": [3.1, 1.2, 0.4], "normal": [1, 0, 0], "surface": "glass", "weapon": "chaincannon", "target": 4294967321 }"#,
        &["F0003", "F0016"],
        &[range("position", -1000000.0, 1000000.0)],
    ),
    c("vfx.weapons", r#"{}"#, &[], &[]),
    c("vfx.plumes", r#"{}"#, &[], &[]),
    c(
        "vfx.set_plume",
        r#"{ "entity": 4294967330, "kind": "duct", "throttle": 0.8 }"#,
        &["F0003"],
        &[range("throttle", 0.0, 2.0)],
    ),
    c("vfx.stats", r#"{}"#, &["F0016"], &[]),
    c("vfx.systems", r#"{ "gpu": true }"#, &["F0016"], &[]),
    c(
        "vfx.describe",
        r#"{ "system": "smoke" }"#,
        &["F0003", "F0016"],
        &[],
    ),
    c(
        "vfx.spawn",
        r#"{ "asset": "fx/smoke.vfx.ron", "origin": [0.0, 1.0, 0.0], "forward": [0.0, 0.0, 1.0] }"#,
        &["F0003", "F0016"],
        &[],
    ),
    c(
        "vfx.add_graph",
        r#"{ "asset": "fx/spark_age_ramp.matgraph.ron", "name": "fx/spark_age_ramp" }"#,
        &["F0003", "F0016"],
        &[],
    ),
    c(
        "vfx.set_param",
        r#"{ "instance": 3, "param": "intensity", "value": 0.5 }"#,
        &["F0003", "F0016"],
        &[],
    ),
    c(
        "vfx.spawn_probe",
        r#"{ "system": "smoke", "seed": 7, "origin": [0.0, 1.0, 0.0], "frames": 2, "max": 64 }"#,
        &["F0003", "F0016"],
        &[range("frames", 1.0, 600.0), range("max", 1.0, 4096.0)],
    ),
    c(
        "vfx.parity",
        r#"{}"#,
        &["F0003", "F0016"],
        &[range("steps", 1.0, 120.0)],
    ),
    c("vfx.fire_lights", r#"{}"#, &["F0016"], &[]),
    c(
        "vfx.spawn_crash_fires",
        r#"{ "position": [120.0, 4.0, -60.0], "count": 40, "scatter_radius": 300.0, "seed": 2026 }"#,
        &["F0016"],
        &[range("count", 0.0, 200.0), range("scatter_radius", 0.0, 5000.0)],
    ),
    c(
        "gameplay.explode",
        r#"{ "center": [0.0, 1.0, 0.0], "preset": "grenade" }"#,
        &["F0016"],
        &[range("tnt_kg", 0.0, 1000000.0), range("radius", 0.0, 500.0)],
    ),
    c("gameplay.explosion_stats", r#"{}"#, &["F0016"], &[]),
    c(
        "gameplay.boulders",
        r#"{ "level": "high", "max": 200, "glow": true, "poses": false }"#,
        &["F0016"],
        &[
            range("max", 0.0, 1000.0),
            range("glow_steps", 0.0, 64.0),
            range("start_k", 798.0, 3000.0),
            range("hot_share", 0.0, 1.0),
        ],
    ),
    c(
        "camera.shock_shake",
        r#"{ "distance_m": 3500.0 }"#,
        &["F0016"],
        &[range("distance_m", 0.0, 1000000000.0)],
    ),
    c(
        "camera.schedule_shock_shake",
        r#"{ "distance_m": 3500.0, "blast_frame": 0 }"#,
        &["F0016"],
        &[range("distance_m", 0.0, 1000000000.0)],
    ),
    c(
        "camera.shake",
        r#"{ "preset": "impact", "origin": [0.0, 0.0, -40.0], "falloff_radius_m": 120.0, "travel_speed_m_s": 343.0 }"#,
        &["F0016"],
        &[
            range("amplitude", 0.0, 10.0),
            range("frequency_hz", 0.0, 1000.0),
            range("duration_s", 0.0, 600.0),
            range("falloff", 0.0, 16.0),
            range("origin", -10000000.0, 10000000.0),
            range("channels", 0.0, 4294967295.0),
            range("falloff_radius_m", 0.0, 10000000.0),
            range("travel_speed_m_s", 0.0, 10000000.0),
            range("yield_kt", 0.0, 1000000.0),
            range("player", 0.0, 255.0),
        ],
    ),
    c("camera.rail_state", r#"{}"#, &["F0003", "F0016"], &[]),
    c(
        "camera.interior_state",
        r#"{}"#,
        &[
            "interior_bad_boom",
            "interior_bad_dt",
            "interior_bad_state",
            "interior_bad_zone",
            "no_world_geom",
        ],
        &[],
    ),
    c("camera.crane_state", r#"{}"#, &["F0003", "F0016"], &[]),
    c(
        "camera.set_rail",
        r#"{ "entity": 4294967300, "position": 12.5 }"#,
        &["F0003", "F0016"],
        &[range("position", -1000000.0, 1000000.0)],
    ),
    c(
        "camera.set_crane",
        r#"{ "entity": 4294967300, "yaw": 30.0, "pitch": 10.0, "length": 5.0 }"#,
        &["F0003", "F0016"],
        &[
            range("yaw", -3600.0, 3600.0),
            range("pitch", -3600.0, 3600.0),
            range("length", -1000000.0, 1000000.0),
            range("mount_yaw", -3600.0, 3600.0),
            range("mount_pitch", -3600.0, 3600.0),
        ],
    ),
    c("camera.shake_sensor", r#"{}"#, &["F0003", "F0016"], &[]),
    c(
        "camera.set_shake_sensor",
        r#"{ "entity": 4294967300, "channels": 2, "gain": 0.5, "combine": "max", "axes": "camera" }"#,
        &["F0003", "F0016"],
        &[range("gain", 0.0, 100.0), range("channels", 0.0, 4294967295.0)],
    ),
    c("camera.walk_bob", r#"{}"#, &["F0003", "F0016"], &[]),
    c(
        "camera.set_walk_bob",
        r#"{ "entity": 4294967300, "vertical_m": 0.012, "leg_length_m": 0.9 }"#,
        &["F0003", "F0016"],
        &[range("vertical_m", 0.0, 0.2), range("leg_length_m", 0.2, 3.0)],
    ),
    c(
        "camera.handheld",
        r#"{ "entity": 4294967300, "preset": "walking", "intensity": 0.8 }"#,
        &["F0003", "F0016"],
        &[range("intensity", 0.0, 4.0), range("stride_m", 0.2, 10.0)],
    ),
    c(
        "camera.photographic_walk",
        r#"{ "entity": 4294967300, "enable": true, "pull_focus": { "distance_m": 3.0, "duration_s": 0.8 } }"#,
        &["F0003", "F0016"],
        &[
            range("shutter_fraction", 0.0, 1.0),
            range("aperture_f_stops", 0.7, 64.0),
        ],
    ),
    c(
        "scene.season",
        r#"{ "season": "autumn" }"#,
        &["F0016"],
        &[range("year_fraction", 0.0, 1.0)],
    ),
    c(
        "render.foliage_shadow",
        r#"{ "softness": 0.25, "alpha_tested": true }"#,
        &["F0003"],
        &[range("softness", 0.0, 0.5)],
    ),
    c("render.capture_frame", r#"{}"#, &[], &[]),
    c(
        "render.capture_plan",
        r#"{ "preset": "showcase_4k60", "name": "forest", "duration_s": 20 }"#,
        &[],
        &[range("bitrate_mbps", 1.0, 500.0)],
    ),
    c("camera.assets", r#"{}"#, &["F0016"], &[]),
    c(
        "camera.validate",
        r#"{ "asset": "third_person" }"#,
        &["F0016", "camera_unknown_asset"],
        &[],
    ),
    c(
        "camera.inspect",
        r#"{ "entity": 4294967300 }"#,
        &["F0003", "F0016", "camera_no_driver"],
        &[],
    ),
    c(
        "camera.set_var",
        r#"{ "entity": 4294967300, "name": "aiming", "value": true }"#,
        &[
            "F0003",
            "F0016",
            "camera_asset_invalid",
            "camera_bad_value",
            "camera_no_driver",
            "camera_unknown_name",
        ],
        &[],
    ),
    c(
        "camera.set_param",
        r#"{ "entity": 4294967300, "name": "boom_length", "value": 5.0 }"#,
        &[
            "F0003",
            "F0016",
            "camera_asset_invalid",
            "camera_bad_value",
            "camera_no_driver",
            "camera_unknown_name",
        ],
        &[],
    ),
    c(
        "camera.set_input",
        r#"{ "entity": 4294967300, "slot": "look", "value": [0.5, 0.0] }"#,
        &[
            "F0003",
            "F0016",
            "camera_asset_invalid",
            "camera_bad_value",
            "camera_no_driver",
            "camera_unknown_name",
        ],
        &[],
    ),
    c(
        "camera.reset_input",
        r#"{ "entity": 4294967300, "slot": "look" }"#,
        &[
            "F0003",
            "F0016",
            "camera_asset_invalid",
            "camera_no_driver",
            "camera_unknown_name",
        ],
        &[],
    ),
    c(
        "camera.push_overlay",
        r#"{ "entity": 4294967300, "rig": "aim", "transition": { "blend": "smooth", "seconds": 0.25 } }"#,
        &[
            "F0003",
            "F0016",
            "camera_asset_invalid",
            "camera_bad_value",
            "camera_no_driver",
            "camera_unknown_rig",
        ],
        &[],
    ),
    c(
        "camera.add_additive",
        r#"{ "entity": 4294967300, "rig": "bump", "order": 3 }"#,
        &[
            "F0003",
            "F0016",
            "camera_asset_invalid",
            "camera_no_driver",
            "camera_order_taken",
            "camera_unknown_rig",
        ],
        &[],
    ),
    c(
        "camera.release_layer",
        r#"{ "entity": 4294967300, "id": 1, "instant": false }"#,
        &[
            "F0003",
            "F0016",
            "camera_asset_invalid",
            "camera_no_driver",
            "camera_unknown_layer_id",
            "camera_unknown_rig",
        ],
        &[],
    ),
    c(
        "camera.hold_overlay",
        r#"{ "entity": 4294967300, "id": 1 }"#,
        &[
            "F0003",
            "F0016",
            "camera_asset_invalid",
            "camera_no_driver",
            "camera_unknown_layer_id",
        ],
        &[],
    ),
    c(
        "camera.load",
        r#"{ "path": "camera/player.camera.ron" }"#,
        &[
            "F0003",
            "F0016",
            "camera_asset_invalid",
            "camera_bad_path",
            "camera_file_not_found",
        ],
        &[],
    ),
    c(
        "camera.set_driver",
        r#"{ "entity": 4294967300, "asset": "third_person", "enabled": true }"#,
        &[
            "F0003",
            "F0016",
            "camera_asset_invalid",
            "camera_no_driver",
            "camera_unknown_asset",
            "camera_unknown_hook",
        ],
        &[],
    ),
    c(
        "vfx.debris_burst",
        r#"{ "origin": [0.0, 0.0, 0.0], "seed": 7, "start_frame": 0, "tier": "High" }"#,
        &["F0016"],
        &[
            range("origin", -1000000.0, 1000000.0),
            range("gravity", 0.1, 100.0),
            range("fps", 1.0, 1000.0),
        ],
    ),
    c("vfx.debris_state", r#"{}"#, &["F0016"], &[]),
    c(
        "vfx.debris_clock",
        r#"{ "frame": 120, "auto": false }"#,
        &["F0016"],
        &[],
    ),
    c(
        "vfx.impact_site",
        r#"{ "center": [0.0, 0.0, 0.0], "at_frame": 120 }"#,
        &["F0016"],
        &[
            range("center", -1000000.0, 1000000.0),
            range("radius", 1.0, 5000.0),
            range("depth", 0.1, 2000.0),
            range("rim_height", 0.0, 500.0),
            range("blanket_radius", 1.0, 20000.0),
            range("scorch_radius", 1.0, 50000.0),
        ],
    ),
    c(
        "vfx.entry_state",
        r#"{ "track": [{ "time": 0, "position": [90000, 80000, 107000] }, { "time": 120, "position": [700, 105.7, 5] }], "time": 5.5, "tier": "full" }"#,
        &["F0003"],
        &[items("track", 64), range("time", -100000.0, 100000.0)],
    ),
    c("render.skinning", r#"{}"#, &[], &[]),
    c(
        "render.set_skinning",
        r#"{ "entity": 4294967301, "method": "dual_quaternion" }"#,
        &["F0003"],
        &[],
    ),
    c(
        "render.glass_view",
        r#"{ "entity": 4294967321 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "render.set_glass_view",
        r#"{ "entity": 4294967321, "mode": "viewer_inside", "inside_specular": 0.15 }"#,
        &["F0003"],
        &[range("inside_specular", 0.0, 1.0)],
    ),
    c("render.canopy_glass", r#"{}"#, &[], &[]),
    c(
        "render.set_canopy_glass",
        r#"{ "shading": "cheap", "nearest_layer_only": true }"#,
        &[],
        &[],
    ),
    c(
        "render.glass_damage",
        r#"{ "entity": 4294967321, "set": "laminate", "stamp": { "point": [0.0, 1.2, 0.5], "energy": 1.0 } }"#,
        &["F0003"],
        &[range("level", 0.0, 3.0)],
    ),
    c(
        "render.mask_decals",
        r#"{ "entity": 4294967301 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "render.set_mask_decals",
        r##"{ "entity": 4294967301, "palette": { "primary": "#8A2B1E", "emissive_intensity": 2.0 }, "decals": [{ "uv_rect": [0.1, 0.1, 0.4, 0.3], "cell": 2, "blend": "alpha" }] }"##,
        &["F0003"],
        &[items("decals", 8)],
    ),
    c(
        "render.hair_strands_get",
        r#"{ "entity": 4294967297 }"#,
        &["F0003"],
        &[],
    ),
    heavy(
        "render.hair_strands_set",
        r#"{ "entity": 4294967297, "path": null }"#,
        &[
            "F0003",
            "groom_bad_path",
            "groom_invalid",
            "groom_io",
            "groom_parse",
            "groom_version",
            "groom_wrong_extension",
        ],
        &[],
    ),
    c("render.hair_get", r#"{ "entity": 4294967297 }"#, &["F0003"], &[]),
    c(
        "render.hair_set",
        r#"{ "entity": 4294967297, "alpha": "hashed", "primary_shift": -0.1, "tip_color": [0.3, 0.2, 0.1], "tip_alpha": 0.4 }"#,
        &[
            "F0003",
            "card_map_dimensions",
            "card_map_image",
            "card_map_params",
        ],
        &[
            range("primary_shift", -1.0, 1.0),
            range("secondary_shift", -1.0, 1.0),
            range("primary_exponent", 1.0, 2048.0),
            range("secondary_exponent", 1.0, 2048.0),
            range("primary_strength", 0.0, 8.0),
            range("secondary_strength", 0.0, 8.0),
            range("transmission", 0.0, 1.0),
            range("shift_noise", 0.0, 1.0),
            range("streak_density", 1.0, 1024.0),
            range("root_alpha", 0.0, 1.0),
            range("tip_alpha", 0.0, 1.0),
        ],
    ),
    c("render.draw_integrity", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_skinned_bounds",
        r#"{ "enabled": true }"#,
        &["F0003"],
        &[],
    ),
    c("render.texture_sets", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_texture_set_census",
        r#"{ "enabled": true }"#,
        &["F0003"],
        &[],
    ),
    c(
        "render.set_anisotropy",
        r#"{ "anisotropy": "4" }"#,
        &["F0003"],
        &[],
    ),
    c("audio.medium", r#"{}"#, &["F0013"], &[]),
    c(
        "audio.propagation",
        r#"{ "position": [500, 0, 0], "category": "explosion" }"#,
        &["F0003", "F0013"],
        &[range("max_distance", 0.001, 100000.0)],
    ),
    heavy(
        "audio.loopgen_render",
        r#"{ "path": "audio/wind.loopgen.ron", "wav": true }"#,
        &["F0003"],
        &[bytes("ron", 16777216)],
    ),
    c("render.get_visbuffer", r#"{}"#, &[], &[]),
    c("render.get_lightmaps", r#"{}"#, &[], &[]),
    c(
        "render.set_lightmaps",
        r#"{ "enabled": true, "intensity": 1.0 }"#,
        &["F0003"],
        &[
            range("intensity", 0.0, 1000.0),
            bytes("path", 4096),
            items("receivers", 4096),
        ],
    ),
    heavy(
        "render.lightmap_encode_report",
        r#"{ "encoding": "bc6h" }"#,
        &["F0003"],
        &[bytes("encoding", 16)],
    ),
    c("audio.mix", r#"{ "reset_meter": false }"#, &["F0013"], &[]),
    c("audio.session", r#"{}"#, &[], &[]),
    c(
        "audio.simulate_interruption",
        r#"{ "phase": "began", "should_resume": true }"#,
        &["audio_session_missing"],
        &[],
    ),
    c("audio.bus_meters", r#"{ "floor": true }"#, &["F0013"], &[]),
    c(
        "audio.program_loudness",
        r#"{ "enable": true, "reset": false }"#,
        &["F0013"],
        &[],
    ),
    c(
        "audio.set_bus",
        r#"{ "bus": "Music", "volume_db": -6, "fade_ms": 250 }"#,
        &["F0003", "F0013"],
        &[
            range("volume_db", -100.0, 24.0),
            range("fade_ms", 0.0, 10000.0),
            bytes("bus", 256),
        ],
    ),
    c(
        "audio.set_limiter",
        r#"{ "enabled": true, "ceiling_db": -1, "release_ms": 80, "linked": true }"#,
        &["F0013"],
        &[range("ceiling_db", -24.0, 0.0), range("release_ms", 1.0, 2000.0)],
    ),
    heavy(
        "audio.render_check",
        r#"{ "seconds": 0.5 }"#,
        &["F0013"],
        &[range("seconds", 0.001, 10.0), bytes("out_dir", 4096)],
    ),
    // Voice capture and loopback (book/agents/voice.md, specs/16 § 3b).
    c("audio.voice", r#"{}"#, &["F0013"], &[]),
    c(
        "audio.capture_start",
        r#"{ "sample_rate": 48000 }"#,
        &["F0013", "capture_headless"],
        &[
            bytes("device", 256),
            range("sample_rate", 8_000.0, 192_000.0),
            range("buffer_secs", 0.05, 30.0),
            range("on_threshold_db", -90.0, 0.0),
            range("off_threshold_db", -90.0, 0.0),
            range("hangover_ms", 0.0, 5_000.0),
            range("window_ms", 1.0, 2_000.0),
        ],
    ),
    c("audio.capture_stop", r#"{}"#, &["F0013"], &[]),
    c("audio.set_talking", r#"{ "talking": true }"#, &["F0013"], &[]),
    c(
        "audio.voice_loopback_start",
        r#"{ "prebuffer_ms": 40 }"#,
        &["F0013"],
        &[range("prebuffer_ms", 0.0, 2_000.0)],
    ),
    c("audio.voice_loopback_stop", r#"{}"#, &["F0013"], &[]),
    c(
        "audio.voice_place",
        r#"{ "mode": "spatial", "gain": 0.8, "pan": -0.5, "cutoff_hz": 4000 }"#,
        &["F0013"],
        &[
            range("gain", 0.0, 1.0),
            range("pan", -1.0, 1.0),
            range("cutoff_hz", 1.0, 20_000.0),
        ],
    ),
    // Voice chat (book/agents/voice-chat.md, specs/59).
    c("voice_chat.status", r#"{}"#, &["F0013"], &[]),
    c(
        "voice_chat.set_channel",
        r#"{ "channel": 2, "join": true }"#,
        &["F0013"],
        &[range("channel", 0.0, 65_535.0), range("radius", 0.0, 1_000_000.0)],
    ),
    c(
        "voice_chat.mute",
        r#"{ "target": "self", "muted": true }"#,
        &["F0013"],
        &[range("volume_pct", 0.0, 200.0)],
    ),
    c("voice_chat.loopback", r#"{ "enabled": false }"#, &["F0013"], &[]),
    c("voice_chat.stats", r#"{}"#, &["F0013"], &[]),
    c(
        "voice_chat.test_source",
        r#"{ "kind": "silence" }"#,
        &["F0013"],
        &[
            range("freq_hz", 20.0, 20_000.0),
            range("level_db", -120.0, 0.0),
            range("as_sender", 0.0, 65_535.0),
        ],
    ),
    c(
        "voice_chat.simulate_network",
        r#"{ "loss_pct": 0, "latency_ms": 0, "seed": 1 }"#,
        &["F0013"],
        &[
            range("loss_pct", 0.0, 95.0),
            range("burst_len", 0.0, 1_000.0),
            range("reorder_pct", 0.0, 100.0),
            range("dup_pct", 0.0, 100.0),
            range("latency_ms", 0.0, 5_000.0),
            range("jitter_ms", 0.0, 5_000.0),
        ],
    ),
    c(
        "voice_chat.mic",
        r#"{ "enabled": false }"#,
        &["F0013"],
        &[
            range("rate", 8_000.0, 192_000.0),
            range("channels", 1.0, 8.0),
            range("freq_hz", 20.0, 20_000.0),
            range("level_db", -120.0, 0.0),
        ],
    ),
    c(
        "voice_chat.settings",
        r#"{ "mode": "push_to_talk" }"#,
        &["F0013"],
        &[
            range("input_gain_db", -60.0, 24.0),
            range("output_gain_db", -60.0, 24.0),
        ],
    ),
    c("voice_chat.talk", r#"{ "pressed": false }"#, &["F0013"], &[]),
    c("voice_chat.relay", r#"{}"#, &["F0013"], &[]),
    c("voice_chat.processing", r#"{ "agc": false }"#, &["F0013"], &[]),
    heavy(
        "terrain.parity",
        r#"{ "eye": [0.0, 0.0] }"#,
        &["F0003"],
        &[items("eye", 2), range("eye", -1000000.0, 1000000.0)],
    ),
    // Contracts for the methods merged from the other v0.1.29 integrators (ADR-1363): the
    // example names the required params only and the errors are the protocol codes the
    // handler module can answer with; refine them with the method's book page.
    c("ui.nav_graph", r#"{}"#, &["ui_not_installed"], &[]),
    c(
        "ui.nav_move",
        r#"{ "direction": "down" }"#,
        &["no_focusables", "ui_not_installed", "unknown_direction"],
        &[],
    ),
    c(
        "ui.nav_lint",
        r#"{}"#,
        &["not_navigable", "ui_not_installed"],
        &[],
    ),
    c("render.get_exposure_settings", r#"{}"#, &["F0003"], &[]),
    c("render.set_exposure_settings", r#"{}"#, &["F0003"], &[]),
    c("render.get_clouds", r#"{}"#, &[], &[]),
    c("render.set_clouds", r#"{}"#, &[], &[]),
    c("render.get_valley_mist", r#"{}"#, &[], &[]),
    c("render.set_valley_mist", r#"{}"#, &[], &[]),
    c(
        "render.probe_valley_mist",
        r#"{ "points": [[0.0, 1.0, 0.0]] }"#,
        &[],
        &[items("points", 64)],
    ),
    c("render.get_weather", r#"{}"#, &[], &[]),
    c("render.set_weather", r#"{}"#, &[], &[]),
    c(
        "render.weather_strike",
        r#"{ "position": [0.0, 0.0, 2000.0], "seed": 7 }"#,
        &[],
        &[],
    ),
    c("render.weather_volumes", r#"{}"#, &[], &[]),
    c("render.scene_wind", r#"{}"#, &[], &[]),
    c(
        "render.set_scene_wind",
        r#"{ "mode": "manual", "wind_m_per_s": [4.0, 1.0] }"#,
        &[],
        &[],
    ),
    c("render.precipitation", r#"{}"#, &[], &[]),
    c("render.set_precipitation", r#"{ "enabled": true }"#, &[], &[]),
    c("render.surface_weather", r#"{}"#, &[], &[]),
    c(
        "render.set_surface_weather",
        r#"{ "mode": "manual", "wetness": 1.0 }"#,
        &[],
        &[],
    ),
    // F0002 with data.reason occlusion_off when the frame has no occlusion view.
    c(
        "render.surface_exposure",
        r#"{ "points": [[0.0, 0.0, 0.0]] }"#,
        &["F0003"],
        &[],
    ),
    c(
        "ui.motion",
        r#"{}"#,
        &["bad_action", "bad_entity", "unknown_entity"],
        &[],
    ),
    c(
        "ui.shortcuts",
        r#"{}"#,
        &["F0003", "F0013", "shortcuts_not_installed"],
        &[],
    ),
    c(
        "ui.shortcut_trigger",
        r#"{ "action": "save" }"#,
        &[
            "F0003",
            "F0013",
            "shortcut_ambiguous",
            "shortcut_inactive",
            "shortcuts_not_installed",
            "unknown_action",
        ],
        &[],
    ),
    c(
        "ui.shortcut_contexts",
        r#"{ "contexts": ["game"] }"#,
        &["F0003", "F0013", "shortcuts_not_installed"],
        &[],
    ),
    c(
        "ui.set_default_font",
        r#"{ "family": null }"#,
        &["bad_family", "ui_not_installed"],
        &[],
    ),
    c("ui.text_shape", r#"{}"#, &["ui_not_installed"], &[]),
    c(
        "ui.text_breaks",
        r#"{ "text": "ฉันกินข้าว" }"#,
        &["bad_locale", "bad_text", "text_too_long", "ui_text_missing"],
        &[],
    ),
    c(
        "ui.inspect",
        r#"{ "node": 4294967310 }"#,
        &[
            "F0003",
            "ui_bad_param",
            "ui_node_ambiguous",
            "ui_node_not_found",
            "ui_node_required",
        ],
        &[],
    ),
    c(
        "ui.pick_at",
        r#"{ "x": 120.0, "y": 48.0, "stack": true }"#,
        &["ui_bad_param"],
        &[],
    ),
    c(
        "ui.highlight",
        r#"{ "node": 4294967310 }"#,
        &[
            "F0003",
            "ui_bad_param",
            "ui_node_ambiguous",
            "ui_node_not_found",
            "ui_node_required",
        ],
        &[],
    ),
    c(
        "ui.a11y_tree",
        r#"{}"#,
        &["bad_entity", "not_in_tree", "ui_not_installed", "unknown_entity"],
        &[],
    ),
    c(
        "ui.a11y_announce",
        r#"{ "text": "Saved" }"#,
        &[
            "a11y_text_missing",
            "bad_priority",
            "bad_text",
            "text_too_long",
            "ui_not_installed",
        ],
        &[],
    ),
    c(
        "ui.a11y_act",
        r#"{ "node": 4294967296, "action": "press" }"#,
        &[
            "a11y_action_missing",
            "a11y_node_missing",
            "a11y_value_missing",
            "bad_action",
            "bad_entity",
            "bad_value",
            "no_scroll_view",
            "node_disabled",
            "node_inert",
            "not_dismissable",
            "text_too_long",
            "ui_not_installed",
            "unknown_node",
            "unsupported_action",
        ],
        &[],
    ),
    c("ui.a11y_platform_tree", "{}", &["platform_bridge_off"], &[]),
    c(
        "ui.a11y_platform_connect",
        r#"{ "connected": true }"#,
        &["bad_connected", "platform_bridge_off"],
        &[],
    ),
    c(
        "ui.a11y_platform_action",
        r#"{ "node": 4294967296, "action": "click" }"#,
        &[
            "a11y_action_missing",
            "a11y_node_missing",
            "a11y_value_missing",
            "bad_action",
            "bad_entity",
            "bad_value",
            "platform_bridge_off",
            "text_too_long",
            "unknown_node",
            "unsupported_action",
        ],
        &[],
    ),
    c(
        "ui.a11y_audit",
        r#"{ "rules": ["a11y_text_contrast"] }"#,
        &[
            "bad_entity",
            "bad_profile",
            "ui_not_installed",
            "unknown_entity",
            "unknown_rule",
        ],
        &[
            Limit::Items {
                param: "rules",
                max: 16,
            },
            Limit::Range {
                param: "min_target",
                min: 1.0,
                max: 512.0,
            },
            Limit::Range {
                param: "text_scale",
                min: 1.0,
                max: 3.0,
            },
        ],
    ),
    c(
        "ui.theme_mode",
        r#"{}"#,
        &[
            "bad_duration",
            "bad_ease",
            "bad_flag",
            "bad_follow",
            "bad_scheme",
            "bad_space",
            "bad_theme",
            "bad_transition",
            "theme_and_follow",
            "ui_not_installed",
            "unknown_theme",
        ],
        &[],
    ),
    c("ui.icons", r#"{}"#, &["ui_not_installed"], &[]),
    c("ui.glyph_atlas", r#"{}"#, &["ui_not_installed"], &[]),
    c(
        "ui.open_popup",
        r#"{ "anchor": 4294967296 }"#,
        &["F0003", "F0013"],
        &[],
    ),
    c("ui.close_popup", r#"{}"#, &["F0003", "F0013"], &[]),
    c("ui.menu", r#"{}"#, &["F0003", "F0013"], &[]),
    c("ui.menu_activate", r#"{ "path": [0] }"#, &["F0003", "F0013"], &[]),
    c("ui.theme_list", r#"{}"#, &["F0003", "F0013"], &[]),
    c("ui.theme_get", r#"{}"#, &["F0003", "F0013"], &[]),
    c("ui.theme_set", r#"{}"#, &["F0003", "F0013"], &[]),
    c(
        "ui.theme_select",
        r#"{ "theme": "dark" }"#,
        &["F0003", "F0013"],
        &[],
    ),
    c("ui.theme_preview", r#"{}"#, &["F0003", "F0013"], &[]),
    c("ui.theme_lint", r#"{}"#, &["F0003", "F0013"], &[]),
    c("ui.theme_reload", r#"{}"#, &["F0003", "F0013"], &[]),
    c("ui.drag_drop", r#"{}"#, &["F0003", "F0013"], &[]),
    c("ui.set_locale", r#"{ "locale": "fr" }"#, &["F0003", "F0013"], &[]),
    c(
        "ui.resolve",
        r#"{ "key": "menu.play" }"#,
        &["F0003", "F0013"],
        &[],
    ),
    c(
        "ui.set_backdrop_blur",
        r#"{ "name": "Panel", "radius": 8 }"#,
        &["F0003", "F0013"],
        &[],
    ),
    c("ui.backdrop_stats", r#"{}"#, &["F0013"], &[]),
    c("level.get_baked_gi_stream", r#"{}"#, &[], &[]),
    c("level.set_baked_gi_stream", r#"{}"#, &["F0003"], &[]),
    c(
        "level.sample_baked_gi",
        r#"{ "points": [[0.0, 1.0, 0.0]] }"#,
        &["F0003"],
        &[],
    ),
    c("level.export_bake", r#"{}"#, &["F0003"], &[]),
    c(
        "render.sample_baked_gi",
        r#"{ "points": [{ "p": [0.0, 1.0, 0.0] }] }"#,
        &["F0003"],
        &[],
    ),
    c("render.get_baked_gi_visibility", r#"{}"#, &["F0003"], &[]),
    c("render.set_baked_gi_visibility", r#"{}"#, &["F0003"], &[]),
    c("render.get_gi_probes", r#"{}"#, &["F0003"], &[]),
    c(
        "render.explain_gi",
        r#"{ "p": [0.0, 1.0, 0.0] }"#,
        &["F0003"],
        &[],
    ),
    c(
        "render.set_gi_debug_overlay",
        r#"{ "mode": "validity" }"#,
        &["F0003"],
        &[],
    ),
    c(
        "render.set_baked_gi_ao",
        r#"{ "probe_relative": true }"#,
        &["F0003"],
        &[],
    ),
    c("render.set_gi_sampling", r#"{ "zh3": true }"#, &["F0003"], &[]),
    c("terrain.water", r#"{}"#, &["F0003"], &[]),
    c("terrain.set_water", r#"{}"#, &["F0003"], &[]),
    c("terrain.grass", r#"{}"#, &["F0003"], &[]),
    c(
        "terrain.grass_at",
        r#"{ "x": 12.5, "z": -40.0 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "terrain.set_grass",
        r#"{ "quality": "high", "shadows": true }"#,
        &["F0003"],
        &[
            range("density_scale", 0.0, 1.0),
            range("range_scale", 0.1, 4.0),
            range("sway_scale", 0.0, 4.0),
        ],
    ),
    c("terrain.grass_set", r#"{}"#, &["F0003"], &[]),
    c(
        "terrain.load_grass_set",
        r#"{ "ron": "GrassSet(version: 1, classes: [GrassClass(name: \"reed\", density: 4.0)])" }"#,
        &["F0003"],
        &[],
    ),
    c("render.get_frame_stats", r#"{}"#, &["F0003"], &[]),
    c("render.get_capabilities", r#"{}"#, &["F0003"], &[]),
    c("render.texture_residency", r#"{}"#, &["F0003"], &[]),
    c("render.bindless_report", r#"{}"#, &["F0003"], &[]),
    c("render.hwrt", r#"{}"#, &[], &[]),
    c(
        "render.headless_draw",
        r#"{"on": true, "width": 2560, "height": 1440}"#,
        &["F0003"],
        &[],
    ),
    c("render.blue_noise", r#"{}"#, &[], &[]),
    c(
        "render.set_blue_noise",
        r#"{ "enabled": false }"#,
        &["F0003"],
        &[],
    ),
    c(
        "render.set_sun_shadow_trace",
        r#"{ "mode": "off" }"#,
        &["F0003"],
        &[],
    ),
    c("render.frame_pipelining", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_frame_pipelining",
        r#"{ "parallel_shadow_plan": false }"#,
        &["F0003"],
        &[],
    ),
    c("render.parallel_encode", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_parallel_encode",
        r#"{ "on": false }"#,
        &["F0003"],
        &[],
    ),
    c("render.get_probe_specular", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_probe_specular",
        r#"{ "mode": "lobe" }"#,
        &["F0003"],
        &[],
    ),
    c("render.probe_specular_lobe", r#"{ "roughness": 0.5 }"#, &[], &[]),
    c("seeing.gi_denoise_check", r#"{}"#, &[], &[]),
    c("render.material_clock", r#"{}"#, &["F0003"], &[]),
    c("render.shadow_stability", r#"{}"#, &["F0003"], &[]),
    c(
        "render.shadow_diagnose",
        r#"{ "eye": [0, 2, 0], "target": [0, 0, -4], "sun": [0.3, -1, 0.2] }"#,
        &["F0003"],
        &[],
    ),
    c("render.frame_gen", r#"{}"#, &["F0003", "F0013"], &[]),
    c("render.set_frame_gen", r#"{}"#, &["F0003", "F0013"], &[]),
    c("render.get_upscalers", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_upscaler",
        r#"{"backend":"tsr"}"#,
        &["F0003", "F0013"],
        &[],
    ),
    c("render.reference_upscale", r#"{}"#, &[], &[]),
    c("render.upscaler_jitter", r#"{}"#, &[], &[]),
    c("render.set_visbuffer", r#"{}"#, &["F0003"], &[]),
    c("render.get_exposure", r#"{}"#, &["F0003"], &[]),
    c("render.temporal_quality", r#"{}"#, &["unknown_scenario"], &[]),
    c("render.exposure_log", r#"{ "action": "start" }"#, &["F0003"], &[]),
    c("ui.key", r#"{ "keys": "Ctrl+C" }"#, &["F0003"], &[]),
    c("ui.text_state", r#"{}"#, &["F0003"], &[]),
    c("ui.text_select", r#"{ "caret": 3 }"#, &["F0003"], &[]),
    c(
        "ui.scroll",
        r#"{ "entity": 4294967296 }"#,
        &[
            "no_bar_parent",
            "not_scrollable",
            "unknown_entity",
            "unknown_scroll_style",
        ],
        &[],
    ),
    c("lifecycle.get", r#"{}"#, &[], &[]),
    c("lifecycle.drill", r#"{}"#, &[], &[]),
    c("thermal.get", r#"{}"#, &[], &[]),
    c("thermal.set_override", r#"{}"#, &[], &[]),
    c("input.touch_controls", r#"{}"#, &[], &[]),
    c("pacing.get", r#"{}"#, &[], &[]),
    c("pacing.set", r#"{ "mode": "interval", "interval": 2 }"#, &[], &[]),
    c(
        "pacing.simulate",
        r#"{ "refresh_hz": 120, "frame_ms": [8, 8, 20], "frames": 600, "cap_fps": 60 }"#,
        &[],
        &[
            range("refresh_hz", 5.0, 500.0),
            range("frames", 1.0, 20000.0),
            range("cap_fps", 1.0, 10000.0),
            range("interval", 1.0, 8.0),
            range("switch_hz", 5.0, 500.0),
            items("frame_ms", 4096),
            range("frame_ms", 0.0, 10000.0),
            range("swapchain_images", 2.0, 8.0),
            range("gpu_ms", 0.0, 10000.0),
            range("latch_ms", 0.0, 1000.0),
            range("stretch", 0.0, 0.95),
        ],
    ),
    c(
        "pacing.trace",
        r#"{ "frames": 60 }"#,
        &[],
        &[range("frames", 1.0, 1024.0)],
    ),
    c("executor.get", r#"{}"#, &[], &[]),
    c(
        "executor.set",
        r#"{ "executor": "single_threaded" }"#,
        &[],
        &[bytes("executor", 32), range("threads", 0.0, 256.0)],
    ),
    c("xr.get", r#"{}"#, &[], &[]),
    c("xr.drive", r#"{ "action": "ready" }"#, &[], &[]),
    c(
        "xr.set_option",
        r#"{ "key": "render_scale", "value": 1.2 }"#,
        &[],
        &[bytes("key", 64)],
    ),
    c("xr.recenter", r#"{}"#, &[], &[]),
    c("xr.capture_eye", r#"{ "eye": "both" }"#, &[], &[]),
    c("xr.layers", r#"{}"#, &[], &[]),
    c("xr.set_quad", r#"{ "id": 1 }"#, &[], &[]),
    c("xr.walk_start", r#"{ "position": [0, 0] }"#, &[], &[]),
    c("xr.walk_set", r#"{ "locomotion": "teleport" }"#, &[], &[]),
    c("render.swapchain", r#"{}"#, &[], &[]),
    c("platform.paths", r#"{}"#, &[], &[]),
    c("platform.icc_profiles", r#"{}"#, &[], &[]),
    c("sim.state_hash", r#"{}"#, &[], &[]),
    c("sim.state_diff", r#"{ "against": {} }"#, &[], &[]),
    // Gameplay tags (ADR-1463): F0003 when the app has no `TagPlugin` or the entity is gone.
    c(
        "tags.list",
        r#"{ "prefix": "Combat" }"#,
        &["F0003"],
        &[bytes("prefix", 256)],
    ),
    c("tags.get", r#"{ "entity": 4294967296 }"#, &["F0003"], &[]),
    c(
        "tags.set",
        r#"{ "entity": 4294967296, "tags": ["Combat.Damage.Fire"], "mode": "add" }"#,
        &["F0003"],
        &[items("tags", 256)],
    ),
    c(
        "tags.query",
        r#"{ "entity": 4294967296, "query": { "Has": "Combat.Damage" } }"#,
        &["F0003"],
        &[],
    ),
    c("tags.validate", r#"{}"#, &["F0003"], &[]),
    c("memory.report", r#"{}"#, &[], &[]),
    c("memory.mark", r#"{}"#, &[], &[]),
    // Froxel fog local lights (ADR-1365): F0003 when the app has no `FogLightPick`.
    c("render.fog_lights", r#"{}"#, &["F0003"], &[]),
    c("render.stats", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_skinned_instancing",
        r#"{ "enabled": false }"#,
        &["F0003"],
        &[],
    ),
    c(
        "seeing.list_resources",
        r#"{ "category": "render_targets" }"#,
        &[],
        &[],
    ),
    heavy(
        "seeing.dump_resource",
        r#"{ "label": "frame hdr", "mip": 0, "format": "exr" }"#,
        &[
            "F0011",
            "format_unsupported",
            "readback_failed",
            "resource_not_copyable",
            "resource_not_found",
            "subresource_out_of_range",
        ],
        &[bytes("out_dir", 4096)],
    ),
    c("water.state", r#"{}"#, &[], &[]),
    c(
        "water.probe",
        r#"{ "at": [[12.0, -3.5]] }"#,
        &[],
        &[items("at", 64), range("at", -1000000.0, 1000000.0)],
    ),
    c(
        "water.set",
        r#"{ "tier": "auto", "debug": "off" }"#,
        &["F0003"],
        &[range("tick", 0.0, 1.0e15)],
    ),
    c(
        "water.surface",
        r#"{ "at": [[12.0, -3.5], [40.0, 8.0]] }"#,
        &[],
        &[items("at", 64), range("at", -1000000.0, 1000000.0)],
    ),
    c(
        "water.raycast",
        r#"{ "origin": [0.0, 30.0, -40.0], "direction": [0.0, -0.4, 1.0], "max_distance": 500.0 }"#,
        &[],
        &[
            range("origin", -1000000.0, 1000000.0),
            range("direction", -1.0e6, 1.0e6),
            range("max_distance", 0.0, 100000.0),
        ],
    ),
    c("water.floaters", r#"{}"#, &["F0003"], &[]),
    c("water.ocean", r#"{}"#, &["F0003"], &[]),
    c("water.ocean_check", r#"{}"#, &["F0003"], &[]),
    c(
        "water.set_mode",
        r#"{ "mode": "fft", "grid": 512 }"#,
        &["F0003"],
        &[range("grid", 0.0, 1024.0)],
    ),
    heavy(
        "water.ocean_cost",
        r#"{ "grids": [256, 512, 1024], "frames": 32 }"#,
        &["F0003"],
        &[items("grids", 4), range("frames", 1.0, 256.0)],
    ),
    c(
        "water.set_caustics",
        r#"{ "enabled": true, "strength": 1.0, "shaft_steps": 12 }"#,
        &["F0003"],
        &[
            range("strength", 0.0, 4.0),
            range("scale", 0.1, 10.0),
            range("speed", 0.0, 8.0),
            range("chromatic", 0.0, 1.0),
            range("shaft_steps", 0.0, 16.0),
        ],
    ),
    c(
        "water.caustics_stats",
        r#"{ "depth": 1.0 }"#,
        &["F0003"],
        &[range("depth", 0.0, 20.0)],
    ),
    c("water.swash_enable", r#"{ "enabled": true }"#, &["F0003"], &[]),
    c(
        "water.swash_set_strip",
        r#"{ "strip_size": [256.0, 48.0], "cell_size": 0.25 }"#,
        &["F0003"],
        &[
            range("cell_size", 0.05, 4.0),
            range("manning", 0.0, 0.5),
            range("foam_gain", 0.0, 8.0),
            range("breaking_index", 0.2, 2.0),
        ],
    ),
    c("water.swash_stats", r#"{}"#, &[], &[]),
    c(
        "vfx.crash",
        r#"{ "position": [700.0, 105.7, 5.0], "ground": "snow", "yield_t": 250.0, "wind": [3.0, 0.0, 1.0], "impact_in": 1.0 }"#,
        &["F0016"],
        &[
            range("position", -1000000.0, 1000000.0),
            range("yield_t", 0.05, 1000.0),
            range("impact_in", 0.0, 600.0),
            range("contact_lead", 0.0, 1.0),
            items("gust_sites", 256),
            range("gust_sites", -1000000.0, 1000000.0),
        ],
    ),
    c("vfx.crashes", r#"{}"#, &[], &[]),
    c(
        "vfx.crash_profile",
        r#"{ "effect": "crash_column", "yield_t": 250.0, "times": [30.0, 60.0], "wind": [4.0, 0.0, 0.0] }"#,
        &[],
        &[
            items("times", 64),
            range("times", 0.0, 240.0),
            range("yield_t", 0.05, 1000.0),
        ],
    ),
    c(
        "vfx.crash_fireball",
        r#"{ "yield_t": 250.0, "times": [1.0, 1.25, 4.0] }"#,
        &[],
        &[
            items("times", 32),
            range("times", 0.0, 30.0),
            range("yield_t", 0.05, 1000.0),
        ],
    ),
    c(
        "vfx.blast_gust",
        r#"{ "position": [-1752.0, 353.2, -2203.0] }"#,
        &[],
        &[range("position", -1000000.0, 1000000.0)],
    ),
    // Terrain ground look (ADR-1408): F0003 when the host inserted no control.
    c("terrain.get_ground_look", r#"{}"#, &["F0003"], &[]),
    c(
        "terrain.set_ground_look",
        r#"{ "preset": "late_winter" }"#,
        &["F0003"],
        &[],
    ),
    c("render.get_aerosol", r#"{}"#, &[], &[]),
    c("render.set_aerosol", r#"{ "angstrom": 1.3 }"#, &[], &[]),
    // Daylight grey-card calibration (ADR-1425): pure compute, F0002 on bad values.
    c("render.grey_card", r#"{ "elevation_deg": 21.0 }"#, &[], &[]),
    // Terrain debug views (ADR-1447): F0003 when the host inserted no control.
    c("terrain.get_debug_view", r#"{}"#, &["F0003"], &[]),
    c(
        "terrain.set_debug_view",
        r#"{ "view": "sun_split" }"#,
        &["F0003"],
        &[],
    ),
    // Post volumes and the physical camera (ADR-1464): F0003 without a camera or entity.
    c("render.post_volumes", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_post_volume",
        r#"{ "entity": 4294967296, "shape": { "kind": "box", "half_extents": [4.0, 3.0, 6.0] }, "overrides": { "exposure_compensation": 1.0 } }"#,
        &["F0003"],
        &[],
    ),
    c("render.get_physical_camera", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_physical_camera",
        r#"{ "exposure_mode": "physical", "aperture": 8.0, "shutter_seconds": 0.004, "iso": 200.0 }"#,
        &["F0003"],
        &[],
    ),
    // Post-volume format v3 (ADR-2323): the LUT switch never needs an entity; gizmos do for one.
    c("render.set_post_volume_luts", r#"{ "enabled": true }"#, &[], &[]),
    c(
        "render.get_curve",
        r#"{ "curve": "master", "x": 0.5 }"#,
        &[],
        &[range("x", 0.0, 1.0)],
    ),
    c("render.post_volume_gizmos", r#"{}"#, &["F0003"], &[]),
    // Runtime lens effects (ADR-1863): F0003 without a camera.
    c("render.lens_effects", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_lens_effects",
        r#"{ "flare_intensity": 2.0, "dirt_intensity": 0.5, "chromatic_aberration": 0.003 }"#,
        &["F0003"],
        &[],
    ),
    // Montages, sync groups and motion warping (ADR-1465, book/agents/montages.md).
    c(
        "anim.montage_state",
        r#"{ "entity": 4294967310 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "anim.montage_play",
        r#"{ "entity": 4294967310, "montage": "attack", "rate": 1.0 }"#,
        &["F0003"],
        &[range("rate", 0.0, 100.0), range("start_time", 0.0, 3600.0)],
    ),
    c(
        "anim.montage_stop",
        r#"{ "entity": 4294967310, "blend": 0.2 }"#,
        &["F0003"],
        &[range("blend", 0.0, 60.0)],
    ),
    c(
        "anim.montage_jump",
        r#"{ "entity": 4294967310, "section": "finish" }"#,
        &["F0003"],
        &[],
    ),
    c(
        "anim.montage_set_warp_target",
        r#"{ "entity": 4294967310, "name": "enemy", "position": [1.5, 0.0, -2.5] }"#,
        &["F0003"],
        &[items("position", 3)],
    ),
    c("anim.sync_state", r#"{ "entity": 4294967310 }"#, &["F0003"], &[]),
    // Scripted warps and the root-motion route (spec 34 M3 and M6, ADR-1644).
    c("anim.warp_state", r#"{ "entity": 4294967310 }"#, &["F0003"], &[]),
    // Montage authoring, reverse and time-stretch (spec 34 M8-M10, ADR-1870).
    c(
        "anim.montage_describe",
        r#"{ "asset": "anim/combo.montage.ron" }"#,
        &["F0003"],
        &[],
    ),
    c(
        "anim.montage_edit",
        r#"{ "asset": "anim/combo.montage.ron", "edit": { "op": "move_segment", "track": 0, "segment": 0, "end": 0.8 } }"#,
        &["F0003"],
        &[],
    ),
    c(
        "anim.montage_slots",
        r#"{ "path": "chars/hero.slots.ron" }"#,
        &["F0003"],
        &[],
    ),
    c(
        "anim.montage_slot_edit",
        r#"{ "path": "chars/hero.slots.ron", "op": { "op": "rename", "from": "upper", "to": "upper_body" } }"#,
        &["F0003"],
        &[],
    ),
    c(
        "anim.montage_control",
        r#"{ "entity": 4294967310, "reverse": true, "duration": 0.6 }"#,
        &["F0003"],
        &[],
    ),
    // The montage command hook (spec 34 § 9, ADR-7216).
    c(
        "anim.montage_commands",
        r#"{ "entity": 4294967310, "record": true }"#,
        &["F0003"],
        &[],
    ),
    c(
        "anim.scripted_warp",
        r#"{ "entity": 4294967310, "op": "add", "id": "dash", "target": "enemy", "duration": 0.5 }"#,
        &["F0003"],
        &[
            range("duration", 0.0, 3600.0),
            range("rotation_fraction", 0.0, 1.0),
        ],
    ),
    c(
        "anim.root_motion_route",
        r#"{ "entity": 4294967310, "route": "only_montages" }"#,
        &["F0003"],
        &[],
    ),
    // Data tables (ADR-1466).
    c("tables.list", r#"{}"#, &[], &[]),
    c(
        "tables.describe",
        r#"{ "path": "tables/weapons.table.ron" }"#,
        &["bad_path", "table_unknown"],
        &[],
    ),
    c(
        "tables.get",
        r#"{ "path": "tables/weapons.table.ron", "key": "rifle" }"#,
        &[
            "bad_key",
            "bad_path",
            "table_encode",
            "table_unknown",
            "table_unknown_key",
        ],
        &[Limit::Items {
            param: "keys",
            max: 10_000,
        }],
    ),
    c(
        "tables.set",
        r#"{ "path": "tables/weapons.table.ron", "key": "rifle", "column": "damage", "value": "45" }"#,
        &[
            "bad_column",
            "bad_edit",
            "bad_key",
            "bad_path",
            "bad_value",
            "table_bad_cell",
            "table_duplicate_key",
            "table_empty_key",
            "table_encode",
            "table_rule",
            "table_unknown",
            "table_unknown_column",
            "table_unknown_key",
        ],
        &[],
    ),
    c("tables.validate", r#"{}"#, &["bad_path", "table_unknown"], &[]),
    c(
        "tables.export",
        r#"{ "path": "tables/weapons.table.ron", "format": "csv" }"#,
        &[
            "bad_format",
            "bad_path",
            "table_encode",
            "table_format_mismatch",
            "table_no_file",
            "table_unknown",
            "table_write_failed",
        ],
        &[],
    ),
    // Extensions (book/agents/plugins.md, specs/57 § 5).
    c("plugin.list", r#"{ "state": "active" }"#, &[], &[]),
    c("plugin.info", r#"{ "id": "dialogue" }"#, &["not_found"], &[]),
    c(
        "plugin.check",
        r#"{ "enabled": ["dialogue"], "platform": "android" }"#,
        &[],
        &[],
    ),
    c(
        "plugin.enable",
        r#"{ "id": "dialogue", "grant": ["agent_method"] }"#,
        &[
            "capability_not_granted",
            "io_failed",
            "manifest_invalid",
            "not_found",
            "not_supported",
            "unknown_capability",
        ],
        &[],
    ),
    c(
        "plugin.disable",
        r#"{ "id": "dialogue" }"#,
        &["io_failed", "manifest_invalid", "not_found", "not_supported"],
        &[],
    ),
    c(
        "plugin.reload",
        r#"{ "id": "dialogue" }"#,
        &[
            "abi_mismatch",
            "load_failed",
            "not_an_extension",
            "not_found",
            "not_supported",
            "reload_failed",
            "restart_required",
        ],
        &[],
    ),
    c(
        "plugin.tool_run",
        r#"{ "id": "dialogue", "name": "dialogue-lint", "args": ["--all"] }"#,
        &[
            "capability_not_granted",
            "load_failed",
            "not_found",
            "tool_output_too_large",
            "tool_timeout",
        ],
        &[],
    ),
    c(
        "plugin.install",
        r#"{ "path": "/tmp/sample_pack", "user_dir": "/tmp/user" }"#,
        &[
            "addon_already_installed",
            "addon_archive",
            "addon_check_failed",
            "io_failed",
            "manifest_invalid",
            "manifest_too_new",
            "path_escape",
        ],
        &[],
    ),
    c(
        "plugin.uninstall",
        r#"{ "id": "sample_pack", "user_dir": "/tmp/user" }"#,
        &["addon_not_installed", "io_failed"],
        &[],
    ),
    c(
        "plugin.update",
        r#"{ "id": "sample_pack", "path": "/tmp/sample_pack", "user_dir": "/tmp/user" }"#,
        &[
            "addon_archive",
            "addon_check_failed",
            "addon_id_mismatch",
            "addon_not_installed",
            "io_failed",
            "manifest_invalid",
            "manifest_too_new",
            "path_escape",
        ],
        &[],
    ),
    c("localization.status", r#"{}"#, &["loc_not_loaded"], &[]),
    c(
        "localization.set_locale",
        r#"{ "locale": "fr-CA" }"#,
        &[
            "bad_flag",
            "bad_locale",
            "loc_not_loaded",
            "loc_unknown_locale",
            "no_settings",
        ],
        &[Limit::Bytes {
            param: "locale",
            max: 64,
        }],
    ),
    c(
        "localization.resolve",
        r#"{ "key": "menu-saves", "args": { "count": 3 } }"#,
        &["bad_args", "bad_key", "loc_not_loaded", "loc_unknown_locale"],
        &[
            Limit::Bytes {
                param: "key",
                max: 256,
            },
            Limit::Bytes {
                param: "locale",
                max: 64,
            },
        ],
    ),
    c(
        "localization.set_pseudo",
        r#"{ "on": true }"#,
        &["bad_flag", "loc_not_loaded"],
        &[],
    ),
    c(
        "localization.validate",
        r#"{ "strict": true }"#,
        &["bad_flag", "loc_not_loaded"],
        &[],
    ),
    c(
        "localization.plural",
        r#"{ "locale": "ru", "numbers": [1, 3, 5, "1.5"] }"#,
        &["bad_locale", "bad_number", "loc_unknown_plural_locale"],
        &[Limit::Items {
            param: "numbers",
            max: 1024,
        }],
    ),
    c(
        "localization.set_key_display",
        r#"{ "on": true }"#,
        &["bad_flag", "loc_not_loaded"],
        &[],
    ),
    c(
        "localization.coverage",
        r#"{ "locale": "fr" }"#,
        &["bad_locale", "loc_not_loaded", "loc_unknown_locale"],
        &[Limit::Bytes {
            param: "locale",
            max: 64,
        }],
    ),
    c(
        "localization.glyph_coverage",
        r#"{ "locale": "fr", "charset": true }"#,
        &["bad_flag", "bad_locale", "loc_not_loaded", "loc_unknown_locale"],
        &[Limit::Bytes {
            param: "locale",
            max: 64,
        }],
    ),
    c(
        "loc.status",
        r#"{}"#,
        &["loc_not_loaded", "loc_unknown_locale"],
        &[Limit::Bytes {
            param: "locale",
            max: 64,
        }],
    ),
    c(
        "loc.check_fit",
        r#"{ "size": "1920x1080" }"#,
        &[
            "fit_bad_document",
            "fit_bad_size",
            "fit_failed",
            "fit_no_documents",
            "fit_unknown_document",
            "loc_not_loaded",
        ],
        &[Limit::Bytes {
            param: "size",
            max: 32,
        }],
    ),
    c(
        "localization.set_audio_locale",
        r#"{ "locale": "ja" }"#,
        &["bad_flag", "bad_locale", "loc_not_loaded", "no_settings"],
        &[Limit::Bytes {
            param: "locale",
            max: 64,
        }],
    ),
    // Ragdoll modes and hits (book/agents/animation.md, ADR-1563 j): F0003 for a missing rig
    // or a rig without a Ragdoll.
    c(
        "anim.ragdoll_set",
        r#"{ "entity": 4294967310, "mode": "limp" }"#,
        &["F0003"],
        &[],
    ),
    c(
        "anim.ragdoll_hit",
        r#"{ "entity": 4294967310, "joint": "spine", "impulse": [0.0, 0.0, -8.0] }"#,
        &["F0003"],
        &[items("impulse", 3), bytes("joint", 256)],
    ),
    c(
        "ui.screens",
        r#"{ "action": "push", "entity": 4294967310 }"#,
        &[
            "already_on_stack",
            "empty_stack",
            "not_a_screen",
            "not_on_top",
            "unknown_entity",
        ],
        &[],
    ),
    // World streaming and HLOD data model (book/agents/world-streaming.md, ADR-1566).
    c(
        "scene.stream_plan",
        r#"{ "cell_size": 100.0, "load_radius": 300.0, "viewers": [[50.0, 50.0]], "cells": [{ "x": 0, "z": 0, "bytes": 1000 }] }"#,
        &[],
        &[
            range("cell_size", 0.001, 10_000_000.0),
            items("viewers", 64),
            items("cells", 100_000),
        ],
    ),
    c(
        "scene.hlod_select",
        r#"{ "cell_size": 100.0, "viewers": [[50.0, 10.0, 50.0]], "cells": [{ "x": 0, "z": 0 }, { "x": 1, "z": 0 }] }"#,
        &[],
        &[
            range("cell_size", 0.001, 10_000_000.0),
            items("viewers", 64),
            items("cells", 100_000),
        ],
    ),
    c(
        "scene.large_position",
        r#"{ "cell_size": 1024.0, "position": [5000000000.0, 12.5, -3000.0] }"#,
        &[],
        &[range("cell_size", 0.001, 10_000_000.0)],
    ),
    // -- Demo recording and the spectator camera (ADR-1569) -----------------------
    heavy(
        "demo.inspect",
        r#"{ "path": "saved/demos/arena-001.regiademo" }"#,
        &[
            "demo_corrupt",
            "demo_invalid",
            "demo_io",
            "demo_parse",
            "demo_too_large",
            "demo_truncated",
            "demo_unsupported_version",
        ],
        &[],
    ),
    heavy(
        "demo.seek_plan",
        r#"{ "path": "saved/demos/arena-001.regiademo", "tick": 600 }"#,
        &[
            "demo_corrupt",
            "demo_invalid",
            "demo_io",
            "demo_no_keyframe",
            "demo_parse",
            "demo_tick_out_of_range",
            "demo_too_large",
            "demo_truncated",
            "demo_unsupported_version",
        ],
        &[range("tick", 0.0, 4294967295.0)],
    ),
    c("spectator.get", r#"{}"#, &[], &[]),
    c(
        "spectator.set",
        r#"{ "position": [0.0, 5.0, 10.0], "yaw": 0.5, "mode": "follow", "target": [0.0, 1.0, 0.0] }"#,
        &[],
        &[range("speed_level", -2147483648.0, 2147483647.0)],
    ),
    c(
        "spectator.step",
        r#"{ "frames": 60, "dt": 0.016, "movement": [0.0, 0.0, 1.0] }"#,
        &[],
        &[range("frames", 0.0, 100000.0)],
    ),
    // The live demo driver and the scrub bar (ADR-1878).
    c("demo.status", r#"{}"#, &["demo_not_installed"], &[]),
    c(
        "demo.record_start",
        r#"{ "level": "arena", "seed": 42, "tick_rate_hz": 60, "keyframe_interval": 60 }"#,
        &["demo_busy", "demo_not_installed"],
        &[
            range("tick_rate_hz", 1.0, 10000.0),
            range("keyframe_interval", 0.0, 4294967295.0),
        ],
    ),
    c(
        "demo.record_stop",
        r#"{ "path": "saved/demos/run-001.frec" }"#,
        &["demo_bad_path", "demo_no_demo", "demo_not_installed"],
        &[],
    ),
    heavy(
        "demo.play",
        r#"{ "path": "saved/demos/run-001.frec" }"#,
        &[
            "demo_busy",
            "demo_corrupt",
            "demo_invalid",
            "demo_io",
            "demo_no_demo",
            "demo_not_installed",
            "demo_parse",
            "demo_too_large",
            "demo_truncated",
            "demo_unsupported_version",
        ],
        &[],
    ),
    c(
        "demo.pause",
        r#"{ "paused": true }"#,
        &["demo_busy", "demo_no_demo", "demo_not_installed"],
        &[],
    ),
    c(
        "demo.seek",
        r#"{ "tick": 600 }"#,
        &[
            "demo_busy",
            "demo_no_demo",
            "demo_no_keyframe",
            "demo_not_installed",
            "demo_tick_out_of_range",
        ],
        &[range("tick", 0.0, 4294967295.0)],
    ),
    c(
        "demo.scrub_bar",
        r#"{ "open": true }"#,
        &["demo_not_installed"],
        &[],
    ),
    c(
        "spectator.bind",
        r#"{ "camera": { "name": "MainCamera" }, "follow": { "name": "Hero" } }"#,
        &["spectator_bad_entity"],
        &[],
    ),
    c(
        "ui.localization",
        r#"{ "action": "pseudo", "text": "Start game" }"#,
        &["no_localization"],
        &[],
    ),
    c(
        "ui.subtitles",
        r#"{ "action": "push", "speaker": "Ana", "text": "Hello", "duration": 2.0 }"#,
        &[
            "subtitle_bad_duration",
            "subtitle_bad_start",
            "subtitle_bad_time",
            "subtitle_empty_text",
            "subtitle_queue_full",
            "unknown_subtitle",
        ],
        &[],
    ),
    c(
        "conversation.play",
        r#"{ "conversation": "intro", "locale": "en" }"#,
        &[
            "channel_busy",
            "conversation_not_found",
            "label_not_found",
            "locale_not_loaded",
            "plugin_missing",
        ],
        &[],
    ),
    c(
        "conversation.say",
        r#"{ "text": "Halt!", "speaker": "guard", "duration_ms": 1500 }"#,
        &[
            "line_not_found",
            "locale_not_loaded",
            "plugin_missing",
            "speaker_not_found",
            "text_too_long",
        ],
        &[],
    ),
    c(
        "conversation.choose",
        r#"{ "run": 1, "index": 0 }"#,
        &[
            "choice_out_of_range",
            "no_choice_pending",
            "plugin_missing",
            "run_not_found",
        ],
        &[],
    ),
    c(
        "conversation.stop",
        r#"{ "run": 1, "fade_ms": 200 }"#,
        &["plugin_missing", "run_not_found"],
        &[],
    ),
    c(
        "conversation.validate",
        r#"{ "conversation": "intro", "strict": true }"#,
        &["conversation_not_found", "locale_not_loaded", "plugin_missing"],
        &[],
    ),
    c(
        "captions.state",
        r#"{ "include_layout": true }"#,
        &["plugin_missing"],
        &[],
    ),
    c(
        "captions.set_options",
        r#"{ "text_scale": 1.5, "caption_mode": true }"#,
        &[
            "bad_flag",
            "invalid_color",
            "invalid_option",
            "no_settings",
            "out_of_range",
            "plugin_missing",
        ],
        &[],
    ),
    c(
        "ui.choice_state",
        r#"{ "widget": 1 }"#,
        &["plugin_missing", "widget_not_found"],
        &[],
    ),
    c(
        "ui.choice_pick",
        r#"{ "index": 0 }"#,
        &[
            "option_disabled",
            "option_out_of_range",
            "plugin_missing",
            "widget_not_found",
        ],
        &[],
    ),
    c("captions.anchor_state", r#"{}"#, &["plugin_missing"], &[]),
    c(
        "captions.set_dialogue_style",
        r#"{ "karaoke": true, "placement": "anchored" }"#,
        &["invalid_placement", "plugin_missing"],
        &[],
    ),
    c(
        "dialogue.list",
        r#"{ "dialogue": "ranger_intro" }"#,
        &["dialogue_unavailable", "dialogue_unknown_asset"],
        &[],
    ),
    c(
        "dialogue.resolve",
        r#"{ "dialogue": "ranger_intro", "line": "greeting", "listeners": ["player"] }"#,
        &[
            "dialogue_no_variant",
            "dialogue_unavailable",
            "dialogue_unknown_asset",
            "dialogue_unknown_line",
            "dialogue_unknown_voice",
        ],
        &[],
    ),
    c(
        "dialogue.play",
        r#"{ "dialogue": "ranger_intro", "line": "greeting" }"#,
        &[
            "dialogue_no_variant",
            "dialogue_unavailable",
            "dialogue_unknown_asset",
            "dialogue_unknown_line",
            "dialogue_unknown_voice",
        ],
        &[],
    ),
    c(
        "dialogue.stop",
        r#"{ "handle": 1 }"#,
        &["dialogue_bad_handle", "dialogue_unavailable"],
        &[],
    ),
    c("subtitle_sets.status", "{}", &["subtitle_sets_unavailable"], &[]),
    c(
        "subtitle_sets.queue",
        r#"{ "cues": [{ "at": 0.0, "until": 2.2, "text": "Hello" }], "duration": 3.0 }"#,
        &["subtitle_sets_bad_cues", "subtitle_sets_unavailable"],
        &[],
    ),
    c(
        "subtitle_sets.stop",
        r#"{ "id": 1 }"#,
        &["subtitle_sets_unavailable", "subtitle_sets_unknown_id"],
        &[],
    ),
    c(
        "subtitle_sets.set_enabled",
        r#"{ "on": true }"#,
        &["subtitle_sets_unavailable"],
        &[],
    ),
    c(
        "subtitle_sets.sync",
        r#"{ "id": 1, "playhead": 2.5 }"#,
        &[
            "subtitle_sets_bad_playhead",
            "subtitle_sets_unavailable",
            "subtitle_sets_unknown_id",
        ],
        &[],
    ),
    // The frame graph (ADR-1552): F0003 without a RuntimeRenderer.
    c("render.graph", r#"{}"#, &["F0003"], &[]),
    // Sequence players (ADR-1614).
    c(
        "sequence.player",
        r#"{ "action": "load", "seq_ron": "(version: 1, name: \"intro\")", "bindings": { "hero": { "name": "Hero" } }, "end": "once", "blend_in": 0.5, "play": true }"#,
        &[
            "bad_action",
            "bad_binding",
            "bad_clip",
            "bad_entity",
            "bad_name",
            "bad_sequence",
            "bad_setting",
            "bad_shots",
            "bad_time",
            "no_player",
            "several_players",
            "too_large",
            "unknown_entity",
            "unknown_player",
        ],
        &[
            bytes("seq_ron", 16777216),
            bytes("shots_ron", 16777216),
            range("blend_in", 0.0, 3600.0),
            range("blend_out", 0.0, 3600.0),
            range("start_delay", 0.0, 86400.0),
        ],
    ),
    // Per-object shadow LOD hints (ADR-1622): F0003 for a missing entity.
    c("render.shadow_lod_hints", r#"{}"#, &[], &[]),
    c(
        "render.set_shadow_lod_hint",
        r#"{ "entity": 4294967301, "max_lod": 1 }"#,
        &["F0003"],
        &[range("max_lod", 0.0, 254.0), range("min_lod", 0.0, 254.0)],
    ),
    heavy("assets.cooked_pack", r#"{ "inspect": true }"#, &["F0016"], &[]),
    // Named terrain holes and runtime height patches (ADR-1595).
    c(
        "terrain.set_hole",
        r#"{ "id": "tunnel_3", "segment": { "from": [-142.8, -286.0], "to": [-170.0, -256.0], "width_m": 20.0 } }"#,
        &[
            "F0003",
            "hole_bad_id",
            "hole_filled_by_layer",
            "hole_too_many",
            "hole_unknown_id",
        ],
        &[bytes("id", 64)],
    ),
    c(
        "terrain.patch_heights",
        r#"{ "col": 512, "row": 640, "width": 32, "height": 16, "fill": 41.5 }"#,
        &[
            "F0003",
            "patch_bad_length",
            "patch_empty",
            "patch_no_target",
            "patch_non_finite",
            "patch_out_of_bounds",
            "patch_queue_full",
            "patch_too_large",
        ],
        &[
            items("heights", 1_048_576),
            items("samples", 1_048_576),
            range("budget", 0.0, 4_194_304.0),
        ],
    ),
    heavy(
        "terrain.apply_operator",
        r#"{ "op": "flatten_pad", "params": { "center": [0, 0], "shape": { "circle": { "radius_m": 20 } }, "feather_m": 10 }, "dry_run": true }"#,
        &[
            "F0003",
            "op_bad_grid",
            "op_bad_param",
            "op_non_finite",
            "op_outline_leaves_grid",
            "op_pad_empty",
            "op_pit_too_small",
            "op_unknown",
            "patch_no_target",
            "patch_queue_full",
        ],
        &[items("rect", 4)],
    ),
    heavy(
        "terrain.analyze",
        r#"{ "kind": "path", "start": [0, 0], "goal": [40, 12], "max_slope_deg": 30 }"#,
        &[
            "F0003",
            "op_bad_grid",
            "op_bad_param",
            "op_non_finite",
            "op_unknown",
        ],
        &[items("rect", 4), items("start", 2), items("goal", 2)],
    ),
    c(
        "terrain.get",
        r#"{ "at": [[0, 0], [12.5, -40]] }"#,
        &["F0003"],
        &[items("at", 64)],
    ),
    // The far backdrop ring (ADR-8459).
    c("terrain.backdrop_status", "{}", &[], &[]),
    // Heightmap export/import, saving holes and the shared wind (ADR-1853).
    heavy(
        "terrain.save_holes",
        r#"{ "path": "maps/arena.level.ron" }"#,
        &["F0003", "holes_write"],
        &[bytes("path", 1024)],
    ),
    heavy(
        "terrain.save_paint",
        r#"{ "path": "maps/arena.level.ron" }"#,
        &["F0003", "height_io_write"],
        &[bytes("path", 1024)],
    ),
    heavy(
        "terrain.load_paint",
        r#"{ "path": "maps/arena.weights.bin" }"#,
        &[
            "F0003",
            "height_io_decode",
            "height_io_read",
            "height_io_size_mismatch",
        ],
        &[bytes("path", 1024)],
    ),
    heavy(
        "terrain.export_heights",
        r#"{ "path": "terrain/sculpted.png" }"#,
        &["F0003", "height_io_bad_format", "height_io_write"],
        &[bytes("path", 1024)],
    ),
    heavy(
        "terrain.import_heights",
        r#"{ "path": "terrain/source.r16", "endian": "little" }"#,
        &[
            "F0003",
            "height_io_bad_format",
            "height_io_decode",
            "height_io_read",
            "height_io_size_mismatch",
        ],
        &[bytes("path", 1024)],
    ),
    c("terrain.wind", r#"{}"#, &[], &[]),
    c(
        "terrain.set_wind",
        r#"{ "direction": [1.0, 0.3], "strength": 1.5, "gust": 0.5 }"#,
        &["F0003", "wind_bad_direction", "wind_bad_style"],
        &[
            range("strength", -1.0e6, 1.0e6),
            range("frequency_scale", -1.0e6, 1.0e6),
            range("gust", -1.0e6, 1.0e6),
        ],
    ),
    heavy(
        "terrain.scatter_stroke",
        r#"{ "class": "pines", "center": [12.0, -30.0], "radius": 20.0, "density": 0.02, "scale_min": 0.8, "scale_max": 1.4, "slope_max": 0.6 }"#,
        &[
            "F0003",
            "scatter_paint_bad_brush",
            "scatter_paint_no_set",
            "scatter_paint_too_large",
            "scatter_paint_unknown_class",
        ],
        &[
            bytes("class", 256),
            range("radius", -1.0e6, 1.0e6),
            range("density", -1.0e6, 1.0e6),
            range("strength", -1.0e6, 1.0e6),
            range("hardness", -1.0e6, 1.0e6),
        ],
    ),
    c("terrain.scatter_paint", r#"{}"#, &["F0003"], &[]),
    heavy(
        "terrain.save_scatter_paint",
        r#"{ "path": "maps/arena.level.ron" }"#,
        &["F0003", "scatter_paint_write"],
        &[bytes("path", 1024)],
    ),
    heavy(
        "terrain.load_scatter_paint",
        r#"{ "path": "maps/arena.scatterpaint.bin" }"#,
        &["F0003", "scatter_paint_decode", "scatter_paint_read"],
        &[bytes("path", 1024)],
    ),
    // Destruction level 2 (ADR-1597).
    c(
        "physics.destruction_define",
        r#"{ "sample": "wall_bridge" }"#,
        &[
            "F0003",
            "destruction_invalid_asset",
            "destruction_invalid_pose",
            "destruction_parse",
            "destruction_version",
        ],
        &[range("position", -1.0e6, 1.0e6), bytes("asset", 4 << 20)],
    ),
    c(
        "physics.destruction_damage",
        r#"{ "kind": "explosion", "center": [0, 1, -4.6], "radius": 1.2, "impulse": 6000 }"#,
        &[
            "F0003",
            "destruction_invalid_damage",
            "destruction_replica",
            "destruction_unknown_chunk",
            "destruction_unknown_id",
        ],
        &[],
    ),
    c(
        "physics.destruction_state",
        r#"{ "events": 16 }"#,
        &["F0003", "destruction_unknown_id"],
        &[range("events", 0.0, 256.0)],
    ),
    c(
        "physics.destruction_budget",
        r#"{ "max_active_chunks": 128 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "physics.destruction_net",
        r#"{ "max_ops_per_tick": 64 }"#,
        &["F0003", "destruction_not_client"],
        &[
            range("max_ops_per_tick", 1.0, 1023.0),
            range("snapshot_parts_per_tick", 1.0, 16.0),
            range("snapshot_part_bytes", 1024.0, 49152.0),
        ],
    ),
    c(
        "physics.destruction_draw",
        r#"{ "debris_lod": 1 }"#,
        &["F0003"],
        &[range("debris_lod", 0.0, 255.0)],
    ),
    c("physics.destruction_playback", r#"{}"#, &["F0003"], &[]),
    c(
        "physics.destruction_load_report",
        r#"{"top":4}"#,
        &["F0003", "destruction_unknown_id"],
        &[range("top", 0.0, 256.0)],
    ),
    c(
        "physics.destruction_fx_table",
        r#"{}"#,
        &[
            "F0003",
            "destruction_fx_invalid",
            "destruction_fx_parse",
            "destruction_fx_version",
        ],
        &[],
    ),
    c("physics.destruction_fx_stats", r#"{}"#, &["F0003"], &[]),
    c("physics.destruction_impact_damage", r#"{}"#, &["F0003"], &[]),
    c(
        "physics.destruction_impact_damage_set",
        r#"{"min_speed":2.5}"#,
        &["F0003", "destruction_impact_invalid", "destruction_unknown_id"],
        &[
            range("max_hits_per_tick", 0.0, 4096.0),
            range("cooldown_ticks", 0.0, 36000.0),
        ],
    ),
    c("net.status", r#"{}"#, &[], &[]),
    c("net.resume", r#"{}"#, &[], &[]),
    c(
        "net.rejections",
        r#"{ "endpoint": "server", "peer": 2 }"#,
        &["net_rejections_bad_peer", "net_unknown_endpoint"],
        &[],
    ),
    c(
        "net.peers",
        r#"{ "endpoint": "server" }"#,
        &["net_unknown_endpoint"],
        &[],
    ),
    c(
        "net.crypto",
        r#"{ "endpoint": "server" }"#,
        &["net_unknown_endpoint"],
        &[],
    ),
    c(
        "net.lockstep",
        r#"{ "endpoint": "host" }"#,
        &["lockstep_unknown_endpoint"],
        &[],
    ),
    // Warm successors (book/agents/net-migration.md, ADR-8853).
    c(
        "net.migration",
        r#"{ "endpoint": "server" }"#,
        &["migration_unknown_endpoint"],
        &[],
    ),
    c(
        "net.force_host_loss",
        r#"{ "endpoint": "server" }"#,
        &[
            "host_loss_disabled",
            "host_loss_invalid",
            "host_loss_not_listening",
        ],
        &[],
    ),
    // Lockstep desync diagnosis (book/agents/net-desync.md, ADR-8455).
    c(
        "net.desync",
        r#"{ "endpoint": "host" }"#,
        &["desync_unknown_endpoint"],
        &[],
    ),
    c(
        "net.desync_inject",
        r#"{ "endpoint": "seat1", "subsystem": "economy", "tick": 120 }"#,
        &[
            "desync_inject_disabled",
            "desync_inject_invalid",
            "desync_no_endpoint",
            "desync_unknown_endpoint",
        ],
        &[],
    ),
    // Lockstep match replays (book/agents/net-lsreplay.md, ADR-8513).
    c(
        "net.replays",
        r#"{ "dir": "saved/replays" }"#,
        &["replay_io"],
        &[],
    ),
    c(
        "net.replay_audit",
        r#"{ "path": "saved/replays/match.lsreplay" }"#,
        &[
            "F0003",
            "replay_game_mismatch",
            "replay_hook_failed",
            "replay_invalid",
            "replay_io",
            "replay_no_hook",
            "replay_not_found",
            "replay_not_lsreplay",
            "replay_too_large",
            "replay_truncated",
            "replay_unknown_record",
            "replay_version_newer",
        ],
        &[],
    ),
    // Published external replication stats (book/agents/net-external-replication.md, ADR-8892).
    c(
        "net.external_stats",
        r#"{ "replication": "world" }"#,
        &["external_bad_params", "external_unknown"],
        &[],
    ),
    // Published shared base stats (book/agents/net-shared-base.md, ADR-16965).
    c(
        "net.shared_base_stats",
        r#"{ "label": "state" }"#,
        &["shared_base_bad_params", "shared_base_unknown"],
        &[],
    ),
    // Contact-lead drawn pose blending (book/agents/net-drawn-contact.md, ADR-17379).
    c(
        "net.drawn_contact",
        r#"{ "label": "world" }"#,
        &["drawn_contact_bad_params", "drawn_contact_unknown"],
        &[],
    ),
    c(
        "net.quality",
        r#"{ "endpoint": "server", "peer": 1 }"#,
        &["net_unknown_endpoint", "peer_unknown"],
        &[],
    ),
    c(
        "net.password_set",
        r#"{ "endpoint": "server", "password": null }"#,
        &["net_no_endpoint", "net_not_server", "net_unknown_endpoint"],
        &[],
    ),
    c(
        "net.conditioner_set",
        r#"{ "endpoint": "server", "profile": "wan", "config": { "loss": 0.05 } }"#,
        &[
            "net_bad_conditioner",
            "net_no_endpoint",
            "net_unknown_endpoint",
            "net_unknown_profile",
        ],
        &[],
    ),
    c("net.rollback", r#"{}"#, &[], &[]),
    // Net model and replication (book/agents/net-model.md, net-replication.md, ADR-1643):
    // F0002 with data.reason (net_not_running, net_not_server, entity_not_replicated,
    // entity_not_found, peer_unknown, message_type_unknown, component_not_replicated).
    c("net.entity", r#"{ "entity": 4294967310 }"#, &[], &[]),
    c("net.messages", r#"{ "type": "Fire" }"#, &[], &[]),
    c("net.peer_flood", r#"{ "peer": 1 }"#, &[], &[]),
    c(
        "net.set_owner",
        r#"{ "entity": 4294967310, "peer": 1 }"#,
        &[],
        &[],
    ),
    c(
        "net.replicated",
        r#"{ "filter": { "component": "Health", "asleep": false }, "limit": 100 }"#,
        &[],
        &[],
    ),
    c("net.entity_state", r#"{ "entity": 4294967310 }"#, &[], &[]),
    c("net.wake", r#"{ "entity": 4294967310 }"#, &[], &[]),
    c("net.set_asleep", r#"{ "entity": 4294967310 }"#, &[], &[]),
    c("net.resend", r#"{ "entity": 4294967310 }"#, &[], &[]),
    c("net.pending_refs", r#"{}"#, &[], &[]),
    c("net.assets", r#"{ "limit": 10 }"#, &[], &[]),
    c("render.foliage_wind", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_foliage_wind",
        r#"{ "wind_m_per_s": [4.0, 1.5] }"#,
        &["F0003"],
        &[],
    ),
    c(
        "render.set_dynamic_caster_shadows",
        r#"{ "mode": "on", "cascades": 2, "local_lights": true }"#,
        &["F0003"],
        &[],
    ),
    c("material.sway", r#"{ "entity": 4294967301 }"#, &["F0003"], &[]),
    c(
        "material.set_sway",
        r#"{ "entity": 4294967301, "sway": { "height_m": 6.0, "stiffness": 0.02 } }"#,
        &["F0003"],
        &[],
    ),
    c("dcc_feed.status", r#"{}"#, &[], &[]),
    c(
        "dcc_feed.items",
        r#"{ "kind": "mesh", "limit": 100 }"#,
        &["F0013"],
        &[bytes("key_glob", 256)],
    ),
    c(
        "dcc_feed.accept",
        r#"{ "session": 1, "remember": true }"#,
        &["F0013"],
        &[],
    ),
    c(
        "dcc_feed.disconnect",
        r#"{ "session": 1, "despawn": false }"#,
        &["F0013"],
        &[],
    ),
    c(
        "dcc_feed.record",
        r#"{ "action": "start", "path": "takes/one.rfdrec" }"#,
        &["F0013"],
        &[bytes("path", 4096)],
    ),
    c(
        "dcc_feed.replay",
        r#"{ "path": "takes/one.rfdrec", "loop": false }"#,
        &["F0013"],
        &[bytes("path", 4096)],
    ),
    c("dcc_feed.listen", r#"{ "enabled": true }"#, &["F0013"], &[]),
    c("dcc_feed.rotate_token", r#"{}"#, &["F0013"], &[]),
    heavy(
        "dcc_feed.bake",
        r#"{ "items": "all", "folder": "live" }"#,
        &["F0013"],
        &[bytes("folder", 4096)],
    ),
    c("dcc_feed.bake_status", r#"{ "job": 1 }"#, &["F0013"], &[]),
    c("procgen.list", r#"{}"#, &["F0003"], &[]),
    c("procgen.get", r#"{ "entity": 4294967301 }"#, &["F0003"], &[]),
    heavy(
        "procgen.run",
        r#"{ "entity": 4294967301, "wait": true }"#,
        &["F0003"],
        &[range("timeout_ms", 0.0, 600_000.0)],
    ),
    c("procgen.cancel", r#"{ "entity": 4294967301 }"#, &["F0003"], &[]),
    c("procgen.clear", r#"{ "entity": 4294967301 }"#, &["F0003"], &[]),
    c("procgen.report", r#"{ "entity": 4294967301 }"#, &["F0003"], &[]),
    heavy(
        "procgen.inspect",
        r#"{ "entity": 4294967301, "node": 2, "limit": 50 }"#,
        &["F0003"],
        &[range("limit", 0.0, 10_000.0), items("attributes", 64)],
    ),
    c(
        "procgen.graph_get",
        r#"{ "path": "procgen/rocks.pgraph.ron" }"#,
        &["F0003"],
        &[],
    ),
    c(
        "procgen.graph_edit",
        r#"{ "path": "procgen/rocks.pgraph.ron", "ops": [{ "op": "set_enabled", "id": 2, "enabled": false }] }"#,
        &["F0003"],
        &[items("ops", 512)],
    ),
    c(
        "procgen.node_types",
        r#"{ "category": "sample" }"#,
        &["F0003"],
        &[],
    ),
    heavy("procgen.bake", r#"{}"#, &["F0003"], &[]),
    heavy("procgen.verify", r#"{}"#, &["F0003"], &[]),
    c("procgen.set_debug", r#"{ "tiles": true }"#, &["F0003"], &[]),
    c("procgen.detach", r#"{ "entity": 4294967301 }"#, &["F0003"], &[]),
    // World streaming runtime (book/agents/streaming-runtime.md, spec 78): F0002 with data.reason
    // (stream_not_enabled, stream_unknown_cell, stream_unknown_source, stream_unknown_pin,
    // stream_source_limit, stream_bad_budget, stream_dev_only, stream_lockstep_stall,
    // stream_format_newer).
    c(
        "stream.open",
        r#"{ "level": "6b1c2f60-0000-4000-8000-000000000001", "mode": "replace" }"#,
        &[],
        &[],
    ),
    c("stream.status", r#"{}"#, &[], &[]),
    c(
        "stream.cells",
        r#"{ "state": "loading", "near": [0.0, 0.0, 0.0], "radius_m": 512.0, "limit": 100 }"#,
        &[],
        &[],
    ),
    c("stream.sources", r#"{}"#, &[], &[]),
    c(
        "stream.pin",
        r#"{ "name": "next stop", "center": [2048.0, 0.0, 512.0], "wait": { "radius_m": 128.0, "readiness": "sim_ready" } }"#,
        &[],
        &[],
    ),
    c("stream.unpin", r#"{ "pin": 1 }"#, &[], &[]),
    c(
        "stream.teleport",
        r#"{ "target": [2048.0, 0.0, 512.0], "wait": "sim_ready" }"#,
        &[],
        &[],
    ),
    c(
        "stream.ready",
        r#"{ "center": [2048.0, 0.0, 512.0], "radius_m": 128.0, "readiness": "sim_ready" }"#,
        &[],
        &[],
    ),
    c(
        "stream.budget_set",
        r#"{ "budgets": { "max_inflight": 4 } }"#,
        &[],
        &[],
    ),
    c(
        "stream.timing_set",
        r#"{ "mode": "lockstep", "latency_steps": 2 }"#,
        &[],
        &[],
    ),
    c("stream.retry", r#"{ "cell": "3_-2" }"#, &[], &[]),
    c("stream.hlod", r#"{}"#, &[], &[]),
    c("stream.origin", r#"{}"#, &[], &[]),
    c("stream.rebase", r#"{ "cell": [2, 0, 0] }"#, &[], &[]),
    c("stream.trace", r#"{ "since_step": 100, "limit": 500 }"#, &[], &[]),
    c("stream.overlay", r#"{ "on": true }"#, &[], &[]),
    c(
        "stream.bounds_set",
        r#"{ "vram_bound": true, "render_residency": true }"#,
        &[],
        &[],
    ),
    c("stream.collision_tiles", r#"{}"#, &[], &[]),
    // Net relevance, priority and budgets (book/agents/net-relevance.md, ADR-1662): F0002 with
    // data.reason (net_not_running, net_not_server, peer_unknown, entity_not_replicated,
    // entity_not_found, profile_invalid, rate_out_of_range, interest_off).
    c("net.relevance", r#"{ "peer": 1, "limit": 100 }"#, &[], &[]),
    c(
        "net.why_not_relevant",
        r#"{ "peer": 1, "entity": 4294967310 }"#,
        &[],
        &[],
    ),
    c("net.bandwidth", r#"{ "peer": 1, "by": "component" }"#, &[], &[]),
    // Bandwidth profiler (book/agents/net-bandwidth-profiler.md, ADR-3258): F0002 with
    // data.reason (net_not_running, net_not_server, peer_unknown, profile_off,
    // window_out_of_range, top_out_of_range).
    c(
        "net.profile_bytes",
        r#"{ "on": true, "window_ticks": 300 }"#,
        &[],
        &[range("window_ticks", 1.0, 3600.0)],
    ),
    c(
        "net.bandwidth_entities",
        r#"{ "connection": 1, "top": 10, "window_ticks": 60 }"#,
        &[],
        &[range("top", 1.0, 1000.0), range("window_ticks", 1.0, 3600.0)],
    ),
    c(
        "net.bandwidth_components",
        r#"{ "connection": 1, "window_ticks": 60 }"#,
        &[],
        &[range("window_ticks", 1.0, 3600.0)],
    ),
    c("net.state_channel", r#"{ "peer": 1 }"#, &[], &[]),
    c("net.entropy_stats", r#"{ "peer": 1 }"#, &[], &[]),
    c(
        "net.set_client_rate",
        r#"{ "peer": 1, "bytes_per_second": 65536 }"#,
        &["net_dev_only"],
        &[],
    ),
    c("net.profiles", r#"{}"#, &[], &[]),
    c(
        "net.grant_relevance",
        r#"{ "entity": 4294967310, "peer": 1, "ticks": 300 }"#,
        &["net_dev_only"],
        &[],
    ),
    // Net proxy interpolation (book/agents/net-interpolation.md, ADR-1662): F0002 with
    // data.reason (net_not_client, entity_not_proxy, delay_out_of_range, net_not_running).
    c("net.interpolation", r#"{}"#, &[], &[]),
    c("net.proxy_timeline", r#"{ "entity": 4294967310 }"#, &[], &[]),
    c("net.set_interp_delay", r#"{ "ms": 100 }"#, &[], &[]),
    // Remote animation (ADR-2551): net_not_running, entity_not_found, entity_not_anim_replicated.
    c(
        "net.anim_state",
        r#"{ "entity": 4294967310 }"#,
        &["entity_not_anim_replicated"],
        &[],
    ),
    // Content chunks (spec 40, ADR-1667).
    c("content.chunks", r#"{}"#, &[], &[]),
    c(
        "content.chunk",
        r#"{ "name": "arena" }"#,
        &["chunk_not_found", "manifest_missing"],
        &[bytes("name", 64)],
    ),
    c(
        "content.why",
        r#"{ "asset": "levels/arena/arena.level.ron" }"#,
        &["asset_not_found", "manifest_missing"],
        &[bytes("asset", 4096)],
    ),
    c(
        "content.request",
        r#"{ "chunks": ["arena"], "priority": "high", "mount_when_done": true }"#,
        &["chunk_cycle", "chunk_not_found", "manifest_missing"],
        &[items("chunks", 1024)],
    ),
    c(
        "content.progress",
        r#"{ "request": 1 }"#,
        &["manifest_missing", "request_not_found"],
        &[],
    ),
    c(
        "content.pause",
        r#"{ "request": 1 }"#,
        &["manifest_missing", "request_finished", "request_not_found"],
        &[],
    ),
    c(
        "content.resume",
        r#"{ "request": 1 }"#,
        &[
            "manifest_missing",
            "request_finished",
            "request_not_found",
            "request_not_paused",
        ],
        &[],
    ),
    c(
        "content.cancel",
        r#"{ "request": 1 }"#,
        &["manifest_missing", "request_finished", "request_not_found"],
        &[],
    ),
    c(
        "content.approve_metered",
        r#"{ "request": 1 }"#,
        &["manifest_missing", "request_finished", "request_not_found"],
        &[],
    ),
    c(
        "content.mount",
        r#"{ "chunk": "arena" }"#,
        &[
            "chunk_base_mismatch",
            "chunk_not_found",
            "chunk_not_installed",
            "manifest_missing",
            "source_not_supported",
        ],
        &[bytes("chunk", 64)],
    ),
    c(
        "content.unmount",
        r#"{ "chunk": "arena", "force": true }"#,
        &[
            "chunk_in_use",
            "chunk_not_found",
            "manifest_missing",
            "source_not_supported",
        ],
        &[bytes("chunk", 64)],
    ),
    c(
        "content.release",
        r#"{ "chunks": ["arena"], "keep": [] }"#,
        &["chunk_in_use", "chunk_not_found", "manifest_missing"],
        &[items("chunks", 1024), items("keep", 1024)],
    ),
    c(
        "content.set_source",
        r#"{ "kind": "dir", "path": "dist/linux/chunks" }"#,
        &["manifest_missing", "source_not_supported"],
        &[bytes("path", 4096), bytes("base_url", 4096)],
    ),
    c(
        "content.check_host",
        r#"{ "base_url": "http://127.0.0.1:9/game" }"#,
        &[
            "chunk_base_mismatch",
            "content_manifest_rollback",
            "content_signature_invalid",
            "content_signature_missing",
            "manifest_missing",
            "source_not_supported",
            "source_unreachable",
        ],
        &[bytes("base_url", 4096)],
    ),
    c(
        "content.inject",
        r#"{ "chunk": "arena", "fault": "corrupt" }"#,
        &["chunk_not_found", "manifest_missing"],
        &[range("after_bytes", 0.0, 1.0e15)],
    ),
    c("content.network", r#"{}"#, &[], &[]),
    // Level directories, data layers and placed levels (spec 37).
    c(
        "level.storage",
        r#"{ "level": "levels/forest.level.ron" }"#,
        &[],
        &[],
    ),
    c(
        "level.convert",
        r#"{ "path": "levels/forest.level.ron", "to": "dir" }"#,
        &[],
        &[],
    ),
    c("level.layers", r#"{ "layer": "night_props" }"#, &[], &[]),
    c(
        "level.set_layer_state",
        r#"{ "layer": "night_props", "state": "live", "recursive": false }"#,
        &[],
        &[],
    ),
    c(
        "level.set_membership",
        r#"{ "entities": [4294967298], "add": ["night_props"] }"#,
        &["F0003"],
        &[items("entities", 4096), items("add", 64), items("remove", 64)],
    ),
    c("level.placed", r#"{}"#, &[], &[]),
    c(
        "level.place_level",
        r#"{ "level": "asset:6f1e2b3c-4d5a-4a35-9d20-3f7a1c2e8b64", "transform": { "translation": [0, 0, 0] } }"#,
        &["F0003"],
        &[],
    ),
    c("level.break_placed", r#"{ "entity": 4294967298 }"#, &[], &[]),
    // The level switch with cancel (ADR-8027): F0003 without the LevelSwitch plugin.
    c(
        "level.switch",
        r#"{ "path": "levels/canyon.level.ron" }"#,
        &["F0003", "level_switch_bad_params"],
        &[bytes("path", 1024)],
    ),
    c("level.switch_status", r#"{}"#, &["F0003"], &[]),
    // The shader-permutation policy (ADR-2026): F0003 without a RuntimeRenderer.
    c("render.permutations", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_permutation_policy",
        r#"{ "enforcement": "fallback", "profile": "DesktopHigh", "graphs": [{ "key": "00000000000000aa" }] }"#,
        &[
            "F0003",
            "permutation_bad_enforcement",
            "permutation_manifest_unreadable",
            "permutation_unknown_profile",
        ],
        &[],
    ),
    // Session lifecycle and the dedicated-server host (book/agents/net-session.md,
    // net-dedicated-server.md, ADR-1663): F0002 with data.reason.
    c("session.state", r#"{}"#, &[], &[]),
    c(
        "session.host",
        r#"{ "mode": "listen", "port": 7777, "level": "levels/arena.level.ron" }"#,
        &[],
        &[],
    ),
    c(
        "session.connect",
        r#"{ "address": "127.0.0.1:7777", "players": ["Ann"] }"#,
        &[
            "net_bad_host_id",
            "net_known_hosts_newer",
            "net_known_hosts_unreadable",
        ],
        &[],
    ),
    c("session.disconnect", r#"{}"#, &[], &[]),
    c(
        "session.travel",
        r#"{ "level": "levels/harbor.level.ron" }"#,
        &[],
        &[],
    ),
    c("session.manifest", r#"{}"#, &[], &[]),
    c("net.conditioner_get", r#"{}"#, &[], &[]),
    c(
        "net.conditioner_apply",
        r#"{ "preset": "bad", "seed": 7 }"#,
        &[],
        &[],
    ),
    c(
        "net.sim_clients",
        r#"{ "action": "add", "count": 8, "input": "random", "seed": 1 }"#,
        &[],
        &[],
    ),
    c("net.stats", r#"{}"#, &[], &[]),
    c("net.traffic", r#"{}"#, &[], &[]),
    c("server.status", r#"{}"#, &[], &[]),
    c("server.kick", r#"{ "player": "3.0", "reason": "afk" }"#, &[], &[]),
    c(
        "server.ban",
        r#"{ "player": "3.0", "duration_s": 3600, "reason": "spam" }"#,
        &[],
        &[],
    ),
    c("server.unban", r#"{ "entry_id": 1 }"#, &[], &[]),
    c("server.bans", r#"{}"#, &[], &[]),
    c(
        "server.change_level",
        r#"{ "level": "levels/arena.level.ron" }"#,
        &[],
        &[],
    ),
    c("server.reload_config", r#"{}"#, &[], &[]),
    c(
        "server.shutdown",
        r#"{ "grace_s": 5, "confirm": true }"#,
        &[],
        &[],
    ),
    c("server.rotation_get", r#"{}"#, &["server_no_rotation"], &[]),
    c("server.rotation_skip", r#"{}"#, &["server_no_rotation"], &[]),
    // A dedicated server's kept world (book/agents/net-server-persistence.md, ADR-3354).
    c(
        "server.save_now",
        r#"{}"#,
        &[
            "persistence_disabled",
            "persistence_encode_failed",
            "persistence_write_failed",
            "server_persistence_missing",
        ],
        &[],
    ),
    c(
        "server.persistence_status",
        r#"{}"#,
        &["server_persistence_missing"],
        &[],
    ),
    c(
        "server.restore",
        r#"{ "slot": 12, "confirm": true }"#,
        &[
            "confirmation_required",
            "persistence_disabled",
            "persistence_save_corrupt",
            "persistence_slot_unknown",
            "server_persistence_missing",
        ],
        &[],
    ),
    // A lockstep server's match rows (book/agents/net-lockstep-server.md, ADR-8558).
    c(
        "server.lockstep_status",
        r#"{}"#,
        &["lockstep_not_running", "server_host_missing"],
        &[],
    ),
    // Spline components (specs/64 § 2.3, book/agents/splines.md).
    c(
        "spline.get",
        r#"{ "entity": 4294967310, "world": false }"#,
        &["F0003"],
        &[],
    ),
    c(
        "spline.set",
        r#"{ "entity": 4294967310, "points": [[0, 0, 0], [10, 0, 0]], "closed": false }"#,
        &["F0003"],
        &[items("points", 4096), items("attrs", 64)],
    ),
    c(
        "spline.edit",
        r#"{ "entity": 4294967310, "ops": [{ "op": "move", "index": 0, "position": [1, 0, 0] }] }"#,
        &["F0003"],
        &[items("ops", 4096)],
    ),
    heavy(
        "spline.sample",
        r#"{ "entity": 4294967310, "count": 3 }"#,
        &["F0003"],
        &[items("at", 100_000), range("count", 1.0, 100_000.0)],
    ),
    c(
        "spline.closest",
        r#"{ "entity": 4294967310, "point": [1, 0, 2] }"#,
        &["F0003"],
        &[items("point", 3)],
    ),
    heavy(
        "spline.bspline_eval",
        r#"{ "degree": 3, "points": [[0, 0, 0], [1, 2, 0], [3, 2, 0], [4, 0, 0]], "count": 3 }"#,
        &[],
        &[
            items("points", 4096),
            items("knots", 4102),
            items("at", 100_000),
            range("count", 1.0, 100_000.0),
        ],
    ),
    c("biome.areas", r#"{}"#, &["F0003"], &[]),
    c("biome.claim", r#"{ "point": [0, 0, 0] }"#, &["F0003"], &[]),
    c("biome.stats", r#"{ "generator": 4294967301 }"#, &["F0003"], &[]),
    c(
        "biome.def_get",
        r#"{ "path": "biomes/meadow.biome.ron" }"#,
        &["F0003"],
        &[],
    ),
    c(
        "biome.def_edit",
        r#"{ "path": "biomes/meadow.biome.ron", "ops": [{ "op": "set", "pointer": "/priority", "value": 5 }] }"#,
        &["F0003"],
        &[items("ops", 256)],
    ),
    c(
        "biome.preview",
        r#"{ "area": 4294967301, "on": true }"#,
        &["F0003"],
        &[],
    ),
    c(
        "biome.validate_ecology",
        r#"{ "path": "biomes/birch.biome.ron" }"#,
        &["F0003"],
        &[],
    ),
    c("procgen.tiles", r#"{ "entity": 4294967301 }"#, &["F0003"], &[]),
    c("procgen.anchors", r#"{}"#, &["F0003"], &[]),
    heavy(
        "procgen.tiles_wait",
        r#"{ "timeout_ms": 1 }"#,
        &["F0003"],
        &[range("timeout_ms", 0.0, 120_000.0)],
    ),
    c(
        "procgen.tiles_set",
        r#"{ "entity": 4294967301, "tier": 0, "build_m": 200 }"#,
        &["F0003"],
        &[],
    ),
    heavy(
        "procgen.tiles_rebuild",
        r#"{ "entity": 4294967301 }"#,
        &["F0003"],
        &[items("cells", 4096)],
    ),
    heavy(
        "procgen.plant_stats",
        r#"{ "graph": "starter/plant_bush.pgraph.ron", "seed": 3 }"#,
        &["F0003"],
        &[],
    ),
    heavy(
        "procgen.plant_build",
        r#"{ "graph": "starter/plant_bush.pgraph.ron", "out": "generated/plants", "variants": 2 }"#,
        &["F0003"],
        &[],
    ),
    heavy(
        "procgen.wfc_solve",
        r#"{ "size": [8, 8], "tiles": [{ "name": "grass", "weight": 3.0 }, { "name": "road" }], "rules": [{ "tile": 1, "dir": "east", "allowed": [1] }], "seed": 1 }"#,
        &[],
        &[items("tiles", 4096), range("max_backtracks", 0.0, 1_000_000.0)],
    ),
    heavy(
        "procgen.profile",
        r#"{ "entity": 4294967301, "threads": [0, 2] }"#,
        &["F0003"],
        &[items("threads", 8)],
    ),
    // Video playback (ADR-1670): F0002 with data.reason video_* (book/agents/video-playback.md).
    c(
        "video.probe",
        r#"{ "source": "movies/intro.video.ron" }"#,
        &[
            "video_container_invalid",
            "video_container_unsupported",
            "video_io_failed",
            "video_limit_exceeded",
            "video_source_not_found",
        ],
        &[bytes("source", 4096)],
    ),
    c("video.list", r#"{}"#, &[], &[]),
    c(
        "video.status",
        r#"{ "player": "intro" }"#,
        &["video_player_not_found"],
        &[],
    ),
    c(
        "video.frame_hash",
        r#"{ "player": "intro", "region": { "x": 0, "y": 0, "w": 64, "h": 64 } }"#,
        &["video_player_not_found"],
        &[],
    ),
    c(
        "video.open",
        r#"{ "player": "intro", "source": "movies/intro.video.ron", "clock": "lockstep", "autoplay": false }"#,
        &[
            "video_codec_patented",
            "video_codec_unsupported",
            "video_container_invalid",
            "video_container_unsupported",
            "video_decode_failed",
            "video_io_failed",
            "video_limit_exceeded",
            "video_player_not_found",
            "video_source_not_found",
            "video_track_not_found",
        ],
        &[bytes("source", 4096), range("phase_offset", 0.0, 86_400.0)],
    ),
    c(
        "video.play",
        r#"{ "player": "intro" }"#,
        &["video_bad_state", "video_player_not_found"],
        &[],
    ),
    c(
        "video.pause",
        r#"{ "player": "intro" }"#,
        &["video_bad_state", "video_player_not_found"],
        &[],
    ),
    c(
        "video.seek",
        r#"{ "player": "intro", "time": 2.5, "mode": "accurate" }"#,
        &[
            "video_bad_state",
            "video_player_not_found",
            "video_seek_out_of_range",
        ],
        &[range("time", -1.0e9, 1.0e9), range("frame", 0.0, 1.0e12)],
    ),
    c(
        "video.step",
        r#"{ "player": "intro", "frames": 30 }"#,
        &["video_bad_state", "video_player_not_found"],
        &[range("frames", 1.0, 10_000.0)],
    ),
    c(
        "video.set_rate",
        r#"{ "player": "intro", "rate": 0.5 }"#,
        &[
            "video_bad_state",
            "video_player_not_found",
            "video_rate_unsupported",
        ],
        &[],
    ),
    c(
        "video.set_loop",
        r#"{ "player": "intro", "mode": "count", "count": 2 }"#,
        &["video_player_not_found"],
        &[],
    ),
    c(
        "video.set_volume",
        r#"{ "player": "intro", "volume": 0.8 }"#,
        &["video_player_not_found"],
        &[range("volume", 0.0, 4.0)],
    ),
    c(
        "video.set_latency",
        r#"{ "player": "intro", "latency": 0.016 }"#,
        &["video_player_not_found"],
        &[range("latency", 0.0, 1.0)],
    ),
    c(
        "video.select_track",
        r#"{ "player": "intro", "kind": "audio", "index": 1 }"#,
        &[
            "video_decode_failed",
            "video_player_not_found",
            "video_source_not_found",
            "video_track_not_found",
        ],
        &[],
    ),
    c(
        "video.skip",
        r#"{ "player": "intro" }"#,
        &["video_player_not_found"],
        &[],
    ),
    c(
        "video.close",
        r#"{ "player": "intro" }"#,
        &["video_player_not_found"],
        &[],
    ),
    c(
        "video.create_player",
        r#"{ "source": "movies/intro.video.ron", "name": "intro", "clock": "lockstep" }"#,
        &["video_not_installed", "video_rate_unsupported"],
        &[bytes("source", 4096), bytes("name", 256)],
    ),
    c(
        "physics.characters",
        r#"{ "entity": 4294967310 }"#,
        &["F0003", "character_not_found"],
        &[],
    ),
    c(
        "anim.ragdoll_settings",
        r#"{ "joint_limits": true, "max_simulated": 8 }"#,
        &["ragdoll_bad_budget", "ragdoll_bad_flag"],
        &[],
    ),
    c(
        "physics.character_traversal",
        r#"{ "entity": 4294967310 }"#,
        &["F0003", "character_not_found", "traversal_not_enabled"],
        &[],
    ),
    c(
        "physics.character_traversal_probe",
        r#"{ "entity": 4294967310, "position": [0.0, 1.2, 0.0], "forward": [0.0, 0.0, -1.0] }"#,
        &[
            "F0003",
            "character_not_found",
            "traversal_bad_param",
            "traversal_not_enabled",
        ],
        &[],
    ),
    c("render.get_dynamic_gi", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_dynamic_gi",
        r#"{ "tier": "low", "enabled": true }"#,
        &[
            "F0003",
            "dynamic_gi_no_renderer",
            "dynamic_gi_unavailable",
            "unknown_gi_tier",
        ],
        &[bytes("tier", 16)],
    ),
    // Net client prediction (book/agents/net-prediction.md, ADR-1793): F0002 with data.reason
    // (net_not_client, net_not_server, entity_not_predicted, peer_unknown, net_not_running).
    c("net.prediction", r#"{}"#, &[], &[]),
    c("net.input_buffer", r#"{ "peer": 1 }"#, &[], &[]),
    c(
        "net.prediction_history",
        r#"{ "entity": 4294967310, "ticks": 8 }"#,
        &[],
        &[],
    ),
    c(
        "net.force_correction",
        r#"{ "entity": 4294967310, "offset": [0.0, 0.0, 1.0] }"#,
        &[],
        &[],
    ),
    c(
        "net.set_input_delay",
        r#"{ "min_ticks": 0, "max_ticks": 4, "max_predicted_ticks": 6 }"#,
        &["input_delay_out_of_range", "net_dev_only"],
        &[],
    ),
    // Net lag compensation (book/agents/net-lag-compensation.md, ADR-1752): F0002 with
    // data.reason (net_not_running, net_not_server, net_not_client, lagcomp_not_installed,
    // peer_unknown, entity_not_found, entity_not_lag_compensated, tick_out_of_history).
    c("lagcomp.stats", r#"{}"#, &[], &[]),
    c("lagcomp.history", r#"{ "entity": 4294967310 }"#, &[], &[]),
    c(
        "lagcomp.raycast",
        r#"{ "peer": 1, "origin": [0, 1.6, 0], "direction": [0, 0, 1], "max_dist": 100 }"#,
        &["lagcomp_dev_only"],
        &[],
    ),
    c("lagcomp.last_queries", r#"{ "limit": 8 }"#, &[], &[]),
    c("lagcomp.echoes", r#"{ "limit": 8 }"#, &[], &[]),
    // Exact-tick joints (ADR-2551): dev builds only (lagcomp_dev_only).
    c(
        "lagcomp.rewound_shapes",
        r#"{ "entity": 4294967310, "tick": 120.5 }"#,
        &["lagcomp_dev_only"],
        &[],
    ),
    // Retargeting and crowds (ADR-1857).
    heavy(
        "anim.retarget_check",
        r#"{ "source": 4294967310, "target": 4294967311, "clip": "walk" }"#,
        &[
            "F0003",
            "bad_foot_plant",
            "bad_setup",
            "bad_skeleton",
            "bad_solver",
            "bone_naming_unknown",
            "missing_joint",
            "no_common_roles",
            "unknown_clip",
        ],
        &[
            bytes("setup", 65536),
            bytes("clip", 1024),
            bytes("source_naming", 1024),
            bytes("target_naming", 1024),
        ],
    ),
    c(
        "anim.crowd_status",
        r#"{ "agent": 12 }"#,
        &["F0003", "bad_agent"],
        &[range("agent", 0.0, 4294967295.0)],
    ),
    // Live retargeting (book/agents/bvh-import.md).
    c(
        "anim.retarget_live_start",
        r#"{ "source": 4294967310, "target": 4294967311, "solver": "WholeBody", "foot_plant": true }"#,
        &[
            "F0003",
            "bad_foot_plant",
            "bad_look_back",
            "bad_setup",
            "bad_skeleton",
            "bad_solver",
            "missing_joint",
            "no_common_roles",
            "too_many_live_sessions",
        ],
        &[bytes("setup", 65536), range("look_back", 0.0, 30.0)],
    ),
    heavy(
        "anim.retarget_live_push",
        r#"{ "session": 0, "clip": "walk", "time": 0.0, "frames": 30, "dt": 0.016 }"#,
        &["bad_live_pose", "unknown_clip", "unknown_live_session"],
        &[
            items("poses", crate::method_limits::MAX_POSES as usize),
            bytes("clip", 1024),
            range("frames", 1.0, crate::method_limits::MAX_POSES as f64),
            range("dt", 0.0, crate::method_limits::MAX_DT),
        ],
    ),
    c(
        "anim.retarget_live_stop",
        r#"{ "session": 0 }"#,
        &["unknown_live_session"],
        &[],
    ),
    c("video.codecs", r#"{}"#, &[], &[]),
    // Video renderer half (ADR-2044): F0002 with data.reason media_* (book/agents/media-render.md).
    c(
        "media.state",
        r#"{ "player": "intro" }"#,
        &["media_player_not_found"],
        &[],
    ),
    c(
        "media.play",
        r#"{ "player": "intro" }"#,
        &[
            "media_control_queue_full",
            "media_not_installed",
            "media_player_not_found",
        ],
        &[],
    ),
    c(
        "media.pause",
        r#"{ "player": "intro" }"#,
        &[
            "media_control_queue_full",
            "media_not_installed",
            "media_player_not_found",
        ],
        &[],
    ),
    c(
        "media.seek",
        r#"{ "player": "intro", "time": 1.5 }"#,
        &[
            "media_control_queue_full",
            "media_not_installed",
            "media_player_not_found",
        ],
        &[],
    ),
    c(
        "media.set_loop",
        r#"{ "player": "intro", "loop": true }"#,
        &[
            "media_control_queue_full",
            "media_not_installed",
            "media_player_not_found",
        ],
        &[],
    ),
    c("render.get_occlusion", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_occlusion",
        r#"{ "two_phase": true }"#,
        &["F0003"],
        &[],
    ),
    c(
        "render.set_shadow_occlusion",
        r#"{ "on": true, "min_casters": 512 }"#,
        &["F0003"],
        &[],
    ),
    c("render.capsule_occlusion", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_capsule_occlusion",
        r#"{ "mode": "on", "strength": 1.0, "max_distance": 40.0 }"#,
        &["F0003"],
        &[],
    ),
    c("render.get_radiance_cache", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_radiance_cache",
        r#"{ "enabled": true, "budget_cells": 2048 }"#,
        &[
            "F0003",
            "radiance_cache_bad_attribution",
            "radiance_cache_bad_budget",
            "radiance_cache_bad_gather",
            "radiance_cache_unavailable",
        ],
        &[],
    ),
    // Lobbies and matchmaking (book/agents/net-lobbies.md, ADR-1877): F0002 with data.reason.
    c("lobby.status", r#"{}"#, &[], &[]),
    c(
        "lobby.list",
        r#"{ "strings": [{ "key": "mode", "op": "eq", "value": "duel" }], "open_slots": 1 }"#,
        &[],
        &[],
    ),
    c(
        "lobby.create",
        r#"{ "visibility": "public", "max_members": 4, "data": { "mode": "duel" } }"#,
        &[],
        &[],
    ),
    c("lobby.join", r#"{ "lobby": "1" }"#, &[], &[]),
    c("lobby.leave", r#"{}"#, &[], &[]),
    c(
        "lobby.set_data",
        r#"{ "key": "map", "value": "harbor" }"#,
        &[],
        &[],
    ),
    c("lobby.ready", r#"{ "ready": true }"#, &[], &[]),
    c("lobby.chat", r#"{ "text": "gl hf" }"#, &[], &[]),
    c(
        "lobby.launch",
        r#"{ "level": "levels/arena.level.ron" }"#,
        &[],
        &[],
    ),
    c(
        "matchmaking.start",
        r#"{ "strings": [{ "key": "mode", "value": "duel" }], "min_players": 2 }"#,
        &[],
        &[],
    ),
    c("matchmaking.cancel", r#"{}"#, &[], &[]),
    c("matchmaking.status", r#"{}"#, &[], &[]),
    // Networked characters (book/agents/net-character.md, ADR-1905): F0002 with data.reason
    // (net_not_running).
    c("net.characters", r#"{}"#, &[], &[]),
    c("net.vehicles", r#"{}"#, &[], &[]),
    c("net.hovers", r#"{}"#, &[], &[]),
    // Loudness at import (book/agents/loudness-import.md, ADR-1855).
    heavy(
        "audio.loudness",
        r#"{ "sound": "door" }"#,
        &["F0003", "F0013", "loudness_decode_failed"],
        &[
            range("target_lufs", -70.0, 0.0),
            bytes("sound", 256),
            bytes("path", 4096),
        ],
    ),
    c(
        "audio.set_loudness_normalization",
        r#"{ "enabled": true, "table": ".regia/cooked/linux/loudness.ron" }"#,
        &[
            "F0003",
            "F0013",
            "loudness_no_table",
            "loudness_table_invalid",
            "loudness_table_unreadable",
            "loudness_unsupported_version",
        ],
        &[bytes("table", 4096)],
    ),
    // Music on the audio clock and the listener (book/agents/audio-music.md, ADR-2517).
    c("audio.music_state", r#"{}"#, &["F0013"], &[]),
    c(
        "audio.music_transition",
        r#"{ "to": "calm", "sync": "next_bar", "crossfade_secs": 2.0 }"#,
        &["F0013", "music_start_failed", "music_unknown_track"],
        &[
            bytes("to", 256),
            bytes("sync", 32),
            range("crossfade_secs", 0.0, 600.0),
        ],
    ),
    c(
        "audio.music_stinger",
        r#"{ "name": "victory", "sync": "next_beat" }"#,
        &[
            "F0013",
            "music_not_playing",
            "music_start_failed",
            "music_unknown_stinger",
        ],
        &[bytes("name", 256), bytes("sync", 32)],
    ),
    c("audio.listener_info", r#"{}"#, &["F0013"], &[]),
    c("ui.view_models", r#"{}"#, &["F0003", "F0013"], &[]),
    c("ui.collection_state", r#"{}"#, &["F0003", "F0013"], &[]),
    c(
        "ui.set_group",
        r#"{ "name": "Panel", "group_opacity": 0.5, "clip": "rounded" }"#,
        &["F0003", "F0013"],
        &[],
    ),
    c("ui.layer_stats", r#"{}"#, &["F0013"], &[]),
    c(
        "ui.set_scale_mode",
        r#"{ "mode": "integer", "reference": [320, 180] }"#,
        &["F0003", "F0013"],
        &[],
    ),
    c(
        "ui.image_assets",
        r#"{ "status": "failed" }"#,
        &["F0003", "F0013"],
        &[],
    ),
    c(
        "render.set_vendor_upscaler",
        r#"{"vendor": "none"}"#,
        &["F0003"],
        &[],
    ),
    // The forward shader's studio axis (ADR-2308): F0003 without a RuntimeRenderer.
    c("render.forward_studio", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_forward_studio",
        r#"{ "mode": "full" }"#,
        &["F0003", "forward_studio_bad_mode"],
        &[],
    ),
    // Per-frame forward variants (ADR-10767): F0003 without a RuntimeRenderer.
    c("render.forward_variants", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_forward_variants",
        r#"{ "mode": "per_frame" }"#,
        &["F0003", "forward_variants_bad_mode"],
        &[],
    ),
    // The terrain's caster proxy for the traced sun (ADR-2310): F0003 without the control.
    c("terrain.trace_proxy", r#"{}"#, &["F0003"], &[]),
    c(
        "terrain.set_trace_proxy",
        r#"{ "spacing_m": 4.0 }"#,
        &["F0003"],
        &[],
    ),
    // Authored collision proxies (ADR-2341): F0016 for an unknown glTF or no AssetServer, F0013
    // for a collision set that does not read.
    c(
        "assets.collision_report",
        r#"{ "mesh": "assets/props/crate.glb" }"#,
        &[
            "F0013",
            "F0016",
            "bad_mesh",
            "collision_set_corrupt",
            "collision_set_invalid",
            "collision_set_unreadable",
            "collision_set_version",
            "collision_set_wrong_type",
        ],
        &[bytes("mesh", 4096)],
    ),
    // Jobs, tests, review, open in editor (book/agents/jobs.md, staged-review.md, ADR-2346): F0002 or
    // F0003 with data.reason.
    c(
        "agent.job_status",
        r#"{ "job": "tests:1", "since": 0 }"#,
        &["F0003", "job_id_invalid", "job_not_found"],
        &[bytes("job", 256), bytes("id", 256)],
    ),
    c(
        "agent.job_cancel",
        r#"{ "job": "tests:1" }"#,
        &["F0003", "job_id_invalid", "job_not_cancellable", "job_not_found"],
        &[bytes("job", 256), bytes("id", 256)],
    ),
    c(
        "agent.run_tests",
        r#"{ "target": "gameplay", "filter": "door_opens" }"#,
        &[
            "run_tests_bad_name",
            "run_tests_busy",
            "run_tests_no_manifest",
            "run_tests_spawn_failed",
        ],
        &[bytes("target", 128), bytes("package", 128), bytes("filter", 128)],
    ),
    // Code methods (book/agents/code.md, ADR-5707): F0002 with data.reason.
    c(
        "agent.build_game",
        r#"{ "profile": "release" }"#,
        &[
            "build_game_bad_name",
            "build_game_busy",
            "build_game_no_manifest",
            "build_game_spawn_failed",
        ],
        &[bytes("profile", 128), bytes("package", 128)],
    ),
    // Pipeline methods (book/agents/cook-package.md, ADR-7217): F0002 with data.reason, F0013 on
    // Android (cook_desktop_only).
    c(
        "agent.cook",
        r#"{ "platform": "linux", "quality": "fast", "dry_run": true }"#,
        &[
            "F0013",
            "cook_bad_platform",
            "cook_bad_quality",
            "cook_busy",
            "cook_desktop_only",
            "cook_no_manifest",
            "cook_spawn_failed",
        ],
        &[],
    ),
    c(
        "agent.package",
        r#"{ "platform": "linux", "profile": "shipping", "dry_run": true }"#,
        &[
            "F0003",
            "F0013",
            "cook_bad_platform",
            "cook_busy",
            "cook_desktop_only",
            "cook_no_manifest",
            "cook_spawn_failed",
            "needs_confirmation",
            "package_bad_container",
            "package_bad_profile",
            "path_outside_project",
        ],
        &[bytes("profile", 128)],
    ),
    c(
        "agent.hot_reload",
        r#"{ "dry_run": true }"#,
        &[
            "editor_not_running",
            "hot_reload_busy",
            "hot_reload_no_game",
            "hot_reload_no_report",
        ],
        &[],
    ),
    c(
        "agent.open_in_editor",
        r#"{ "asset": "prefabs/door.prefab.ron" }"#,
        &[
            "F0003",
            "editor_not_running",
            "open_in_editor_no_code_editor",
            "open_in_editor_unsupported",
        ],
        &[
            bytes("asset", 4096),
            bytes("file", 4096),
            range("line", 1.0, 1.0e7),
        ],
    ),
    c(
        "review.propose",
        r#"{ "changes": [{ "path": "materials/door.material.ron", "text": "(base_color: (0.8, 0.3, 0.2, 1.0))\n" }], "reason": "warmer door color, as asked" }"#,
        &[
            "review_not_text",
            "review_path_denied",
            "review_queue_full",
            "review_too_large",
        ],
        &[items("changes", 64), bytes("reason", 4096), bytes("title", 256)],
    ),
    c("review.list", r#"{ "status": "pending" }"#, &[], &[]),
    c(
        "review.diff",
        r#"{ "id": 1 }"#,
        &["F0003", "review_change_not_found"],
        &[],
    ),
    c(
        "review.accept",
        r#"{ "set": 1, "note": "looks right" }"#,
        &[
            "review_already_decided",
            "review_change_not_found",
            "review_conflict",
            "review_path_denied",
            "review_write_failed",
        ],
        &[items("ids", 256), bytes("note", 4096)],
    ),
    c(
        "review.reject",
        r#"{ "ids": [2], "note": "wrong file" }"#,
        &["review_already_decided", "review_change_not_found"],
        &[items("ids", 256), bytes("note", 4096)],
    ),
    // Golden tools (book/agents/goldens.md, ADR-2821): F0002 or F0003 with data.reason.
    c(
        "agent.golden_test",
        r#"{ "name": "sponza" }"#,
        &[
            "F0003",
            "golden_ambiguous",
            "golden_bad_name",
            "golden_no_test",
            "golden_unknown",
            "run_tests_busy",
            "run_tests_no_manifest",
        ],
        &[bytes("name", 128)],
    ),
    c(
        "agent.bless_golden",
        r#"{ "name": "sponza", "reason": "the new sun angle is intended", "job": "golden:1" }"#,
        &[
            "F0003",
            "golden_already_pending",
            "golden_ambiguous",
            "golden_bad_name",
            "golden_job_mismatch",
            "golden_job_not_found",
            "golden_job_not_run",
            "golden_reason_required",
            "golden_stale",
            "golden_unchanged",
            "golden_unknown",
            "review_queue_full",
        ],
        &[bytes("name", 128), bytes("reason", 4096), bytes("job", 256)],
    ),
    // The frame profiler (ADR-2323): F0003 without a profiler or (capture) a project root.
    c("profiler.set_capture", r#"{ "flame": true }"#, &["F0003"], &[]),
    c(
        "profiler.frame",
        r#"{ "frames": 60, "depth": 8 }"#,
        &["F0003"],
        &[
            range("frames", 1.0, 300.0),
            range("depth", 1.0, 32.0),
            range("max_nodes", 1.0, 5000.0),
            range("entities", 1.0, 200.0),
        ],
    ),
    c(
        "profiler.capture",
        r#"{ "path": "captures/frame.rprof.json", "frames": 60 }"#,
        &["F0003"],
        &[
            range("frames", 1.0, 300.0),
            range("depth", 1.0, 32.0),
            range("max_nodes", 1.0, 5000.0),
        ],
    ),
    // F0003 without a project root or a capture file (F0002, a file that is not a capture, is
    // universal).
    c(
        "profiler.compare",
        r#"{ "a": "captures/before.rprof.json", "b": "captures/after.rprof.json" }"#,
        &["F0003"],
        &[range("top", 1.0, 5000.0)],
    ),
    // F0003 without a profiler or while the timeline is off (ADR-7325, ADR-14888).
    c(
        "profiler.timeline",
        r#"{ "max_spans": 1000 }"#,
        &["F0003"],
        &[range("max_spans", 1.0, 100000.0), range("frames", 1.0, 300.0)],
    ),
    // Answers without a profiler (frame numbers read 0); F0002 bad_names, bad_since_mark and
    // bad_modules are universal.
    c(
        "profiler.counters",
        r#"{ "names": ["enemies_alive"], "since_mark": 0, "modules": true }"#,
        &[],
        &[],
    ),
    // F0003 without a profiler or while the timeline is off (ADR-14888).
    c(
        "profiler.range_table",
        r#"{ "mode": "instance", "sort": "inclusive", "limit": 50 }"#,
        &["F0003"],
        &[range("frames", 1.0, 300.0), range("limit", 1.0, 5000.0)],
    ),
    c(
        "profiler.find",
        r#"{ "query": "render", "direction": "next", "limit": 50 }"#,
        &["F0003"],
        &[range("frames", 1.0, 300.0), range("limit", 1.0, 5000.0)],
    ),
    // F0003 without a profiler or while the timeline is off (ADR-15117).
    c(
        "profiler.call_trees",
        r#"{ "span": "sim", "depth": 8 }"#,
        &["F0003"],
        &[range("frames", 1.0, 300.0), range("depth", 1.0, 32.0)],
    ),
    c(
        "profiler.export",
        r#"{ "table": "frame_history", "format": "csv" }"#,
        &["F0003"],
        &[range("frames", 1.0, 300.0), range("max_spans", 1.0, 100000.0)],
    ),
    c(
        "profiler.advise",
        r#"{ "frames": 60, "target_ms": 16.67, "top": 8 }"#,
        &[
            "profiler_advise_bad_params",
            "profiler_no_frames",
            "profiler_verify_busy",
        ],
        &[],
    ),
    c(
        "world.hlod_proxy",
        r#"{ "level": "00000000-0000-0000-0000-000000000abc", "node": 0 }"#,
        &[
            "hlod_index_unreadable",
            "hlod_no_proxies",
            "hlod_node_unknown",
            "hlod_voxels_unreadable",
        ],
        &[],
    ),
    c(
        "render.set_light_profile",
        r#"{ "name": "lights/downlight.ies", "entity": 4294967301 }"#,
        &["F0003"],
        &[],
    ),
    heavy(
        "seeing.temporal_chart",
        r#"{ "pan_px": 2, "frames": 120, "scale": 0.67, "upscaler": "tsr" }"#,
        &[
            "temporal_chart_no_device",
            "temporal_chart_render_failed",
            "temporal_chart_unknown_upscaler",
            "temporal_chart_vendor_upscaler",
        ],
        &[
            range("pan_px", -32.0, 32.0),
            range("orbit_deg", -32.0, 32.0),
            range("frames", 2.0, 480.0),
            range("scale", 0.25, 1.0),
            bytes("upscaler", 32),
        ],
    ),
    // Angular CCD sweep (ADR-2423): F0003 when an `entity` side is missing or has no Collider.
    c(
        "physics.time_of_impact",
        r#"{ "a": { "shape": { "kind": "box", "half_extents": [1.0, 0.02, 0.02] } }, "b": { "shape": { "kind": "box", "half_extents": [2.0, 0.01, 2.0] }, "position": [0, 0.5, 0] }, "motion": { "duration": 0.1, "a": { "angular": [0, 0, 60] } } }"#,
        &["F0003"],
        &[range("max_iterations", 1.0, 100000.0)],
    ),
    // Particle liquid (regia_fluid, ADR-2441): lowercase reasons in data.reason, book/agents/fluid.md.
    c(
        "fluid.create",
        r#"{ "preset": "dam_break", "particle_cap": 20000 }"#,
        &[],
        &[
            range("cell_size", 0.001, 10.0),
            range("particle_cap", 1.0, 2000000.0),
        ],
    ),
    c(
        "fluid.add_emitter",
        r#"{ "id": 1, "kind": "source", "center": [0.2, 0.5, 0.05], "velocity": [1, 0, 0] }"#,
        &["F0003"],
        &[range("radius", 0.0, 1000.0)],
    ),
    heavy(
        "fluid.step",
        r#"{ "id": 1, "steps": 60 }"#,
        &["F0003"],
        &[range("steps", 0.0, 600.0)],
    ),
    c("fluid.stats", r#"{ "id": 1 }"#, &["F0003"], &[]),
    heavy(
        "fluid.bake",
        r#"{ "id": 1, "steps": 120, "path": "fluid/dam.fluidcache" }"#,
        &["F0003"],
        &[range("steps", 1.0, 600.0)],
    ),
    c("fluid.play", r#"{ "id": 1, "frame": 30 }"#, &["F0003"], &[]),
    c("fluid.destroy", r#"{ "id": 1 }"#, &["F0003"], &[]),
    // The known-hosts store (ADR-2416).
    c(
        "net.known_hosts",
        r#"{}"#,
        &[
            "net_known_hosts_newer",
            "net_known_hosts_no_store",
            "net_known_hosts_unreadable",
        ],
        &[],
    ),
    c(
        "net.trust",
        r#"{ "host": "203.0.113.7:7777", "key": "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a" }"#,
        &[
            "net_bad_host_id",
            "net_bad_server_key",
            "net_known_hosts_full",
            "net_known_hosts_newer",
            "net_known_hosts_no_store",
            "net_known_hosts_unreadable",
            "net_known_hosts_write_failed",
        ],
        &[bytes("host", 256)],
    ),
    c(
        "net.forget",
        r#"{ "host": "203.0.113.7:7777" }"#,
        &[
            "net_bad_host_id",
            "net_known_hosts_newer",
            "net_known_hosts_no_store",
            "net_known_hosts_unreadable",
            "net_known_hosts_write_failed",
        ],
        &[bytes("host", 256)],
    ),
    c("net.player_stats", r#"{}"#, &[], &[]),
    c("net.stats_overlay", r#"{ "visible": true }"#, &[], &[]),
    c("net.handoffs", r#"{}"#, &[], &[]),
    // Connectionless server bots (book/agents/net-session-players.md, ADR-3346).
    c(
        "net.bots",
        r#"{ "action": "add", "reaction_ticks": 4, "aim_error_radians": 0.05, "perception_radius": 30 }"#,
        &[
            "bot_limit",
            "bot_unknown",
            "bots_unavailable",
            "invalid_value",
            "net_not_running",
            "net_not_server",
            "player_slot_unavailable",
        ],
        &[],
    ),
    // The terrain editing remainder (ADR-2411, book/agents/level-terrain.md).
    c(
        "terrain.level_terrain",
        r#"{ "level": "maps/arena.level.ron" }"#,
        &["level_terrain_invalid"],
        &[bytes("level", 1024)],
    ),
    c(
        "terrain.set_level_terrain",
        r#"{ "terrain": { "layers": "maps/arena/terrain.layers.ron", "height_scale_m": 120.0 } }"#,
        &["level_terrain_invalid"],
        &[],
    ),
    heavy(
        "terrain.load_level_terrain",
        r#"{ "level": "maps/arena.level.ron" }"#,
        &[
            "level_terrain_decode",
            "level_terrain_invalid",
            "level_terrain_mapping",
            "level_terrain_read",
        ],
        &[bytes("level", 1024)],
    ),
    c(
        "terrain.grass_density_stroke",
        r#"{ "path": [[0.0, 0.0], [12.0, 4.0]], "radius": 6.0, "target": 0.0 }"#,
        &["F0003", "grass_density_bad_stroke", "grass_density_unreadable"],
        &[
            items("path", 4096),
            range("radius", 0.0, 4096.0),
            range("hardness", 0.0, 1.0),
            range("strength", 0.0, 1.0),
            range("target", 0.0, 1.0),
            range("texel_m", 0.0, 4096.0),
        ],
    ),
    c("terrain.undo_grass_density", r#"{}"#, &[], &[]),
    c("terrain.redo_grass_density", r#"{}"#, &[], &[]),
    // Non-destructive terrain edit layers (ADR-7825).
    c(
        "terrain.edit_layers",
        r#"{}"#,
        &["F0003", "edit_layer_no_terrain"],
        &[],
    ),
    c(
        "terrain.edit_layer_create",
        r#"{ "name": "Hills" }"#,
        &[
            "F0003",
            "edit_layer_bad_name",
            "edit_layer_limit",
            "edit_layer_no_terrain",
        ],
        &[],
    ),
    c(
        "terrain.edit_layer_set",
        r#"{ "layer": "Hills", "enabled": false }"#,
        &[
            "F0003",
            "edit_layer_bad_name",
            "edit_layer_bad_opacity",
            "edit_layer_hidden",
            "edit_layer_locked",
            "edit_layer_no_terrain",
            "edit_layer_not_found",
        ],
        &[range("opacity", 0.0, 1.0)],
    ),
    c(
        "terrain.edit_layer_delete",
        r#"{ "layer": "Hills" }"#,
        &[
            "F0003",
            "edit_layer_locked",
            "edit_layer_no_terrain",
            "edit_layer_not_found",
        ],
        &[],
    ),
    c(
        "terrain.edit_layer_reorder",
        r#"{ "layer": "Hills", "index": 0 }"#,
        &["F0003", "edit_layer_no_terrain", "edit_layer_not_found"],
        &[],
    ),
    c(
        "terrain.edit_layer_flatten",
        r#"{}"#,
        &[
            "F0003",
            "edit_layer_locked",
            "edit_layer_no_terrain",
            "edit_layer_size_mismatch",
        ],
        &[],
    ),
    c(
        "terrain.edit_layer_weights",
        r#"{ "col": 1, "row": 1 }"#,
        &["F0003", "edit_layer_no_terrain", "edit_layer_not_found"],
        &[],
    ),
    c(
        "terrain.edit_layer_paint_weights",
        r#"{ "layer": "Hills", "col": 1, "row": 1, "channels": [0.0, 1.0] }"#,
        &[
            "F0003",
            "edit_layer_bad_weight",
            "edit_layer_hidden",
            "edit_layer_locked",
            "edit_layer_no_terrain",
            "edit_layer_not_found",
            "edit_layer_owned",
        ],
        &[],
    ),
    c(
        "terrain.edit_layer_procgen",
        r#"{ "layer": "Hills", "graph": "assets/hills.pgraph.ron", "output": "height" }"#,
        &[
            "F0003",
            "edit_layer_bad_target",
            "edit_layer_no_terrain",
            "edit_layer_not_found",
        ],
        &[],
    ),
    c(
        "terrain.grass_density",
        r#"{}"#,
        &["F0003", "grass_density_none"],
        &[],
    ),
    heavy(
        "terrain.save_grass_density",
        r#"{ "path": "maps/arena.level.ron" }"#,
        &["F0003", "grass_density_none", "grass_density_write"],
        &[bytes("path", 1024)],
    ),
    heavy(
        "terrain.load_grass_density",
        r#"{ "path": "maps/arena.grassdensity.bin" }"#,
        &["F0003", "grass_density_decode", "grass_density_read"],
        &[bytes("path", 1024)],
    ),
    heavy(
        "terrain.scatter_rules",
        r#"{ "path": "maps/arena.scatter.ron" }"#,
        &["F0003", "scatter_rules_invalid", "scatter_rules_read"],
        &[bytes("path", 1024)],
    ),
    heavy(
        "terrain.set_scatter_rule",
        r#"{ "path": "maps/arena.scatter.ron", "class": "rocks", "field": "density", "value": 0.5 }"#,
        &[
            "F0003",
            "scatter_rules_field",
            "scatter_rules_invalid",
            "scatter_rules_read",
            "scatter_rules_write",
        ],
        &[bytes("path", 1024), bytes("class", 256), bytes("field", 256)],
    ),
    // Spec 50 remainder (ADR-2410): F0002 with data.reason media_* / video_* (book/agents/video-boot-and-cues.md).
    c("media.boot_state", r#"{}"#, &[], &[]),
    c("media.boot_skip", r#"{}"#, &["media_not_installed"], &[]),
    c(
        "media.set_visible",
        r#"{ "player": "wall", "visible": false }"#,
        &["media_player_not_found"],
        &[],
    ),
    c(
        "media.cues",
        r#"{ "player": "intro" }"#,
        &["media_player_not_found"],
        &[],
    ),
    c("media.decoders", r#"{}"#, &["media_not_installed"], &[]),
    c(
        "media.validate",
        r#"{ "source": "movies/intro.webm" }"#,
        &[
            "video_codec_patented",
            "video_codec_unsupported",
            "video_container_invalid",
            "video_container_unsupported",
            "video_source_not_found",
        ],
        &[],
    ),
    c("procgen.load_report", r#"{}"#, &["F0003"], &[]),
    c("ai.bt_get", r#"{ "path": "assets/ai/guard.bt.ron" }"#, &[], &[]),
    c(
        "ai.bt_validate",
        r#"{ "path": "assets/ai/guard.bt.ron" }"#,
        &[],
        &[],
    ),
    c(
        "ai.bt_edit",
        r#"{ "path": "assets/ai/guard.bt.ron", "create": true, "save": false, "ops": [ { "op": "add_node", "kind": "selector", "name": "root" }, { "op": "add_node", "kind": "leaf", "parent": 0, "task": "game::Patrol" } ] }"#,
        &[],
        &[items("ops", 512)],
    ),
    c("ai.bt_live", r#"{ "entity": 4294967296 }"#, &[], &[]),
    // Camera-target and world-space UI (ADR-2406, book/agents/ui.md).
    c(
        "ui.world_click",
        r#"{ "origin": [0, 1.6, 4], "direction": [0, 0, -1] }"#,
        &["F0003", "F0013"],
        &[],
    ),
    c(
        "ui.set_target",
        r#"{ "root": "hud", "target": { "world": { "size": [512, 256], "ppm": 256 } } }"#,
        &["F0003", "F0013"],
        &[],
    ),
    c("ui.targets", r#"{}"#, &["F0003", "F0013"], &[]),
    // Entity kinds and the project map (ADR-2488).
    c("kinds.list", r#"{}"#, &[], &[]),
    c(
        "kinds.of",
        r#"{ "entity": 4294967297 }"#,
        &["kind_not_found"],
        &[],
    ),
    c(
        "kinds.lint",
        r#"{ "strictness": "warn" }"#,
        &["describe_no_project", "kind_bad_param"],
        &[],
    ),
    c(
        "project.describe",
        r#"{ "write": false }"#,
        &["describe_no_project", "describe_write_failed"],
        &[],
    ),
    // The `mods://` file system (ADR-2418).
    c("mods.list", r#"{ "conflicts": true }"#, &[], &[]),
    c(
        "mods.mount",
        r#"{ "id": "example.units", "path": "mods/units", "kind": "auto" }"#,
        &[
            "mods_duplicate",
            "mods_id_invalid",
            "mods_io",
            "mods_pak",
            "mods_path_escape",
            "mods_path_invalid",
            "mods_symlink",
            "mods_too_large",
        ],
        &[bytes("id", 64), bytes("path", 4096)],
    ),
    c(
        "mods.unmount",
        r#"{ "id": "example.units" }"#,
        &["mods_unknown_mod"],
        &[],
    ),
    c(
        "mods.order",
        r#"{ "order": ["base", "example.units"] }"#,
        &["mods_order_invalid"],
        &[items("order", 256)],
    ),
    c("mods.hash", r#"{ "publish": false }"#, &[], &[]),
    c(
        "mods.read",
        r#"{ "path": "mods://data/units.ron" }"#,
        &[
            "mods_changed",
            "mods_io",
            "mods_not_found",
            "mods_pak",
            "mods_path_escape",
            "mods_path_invalid",
            "mods_symlink",
            "mods_unknown_mod",
        ],
        &[bytes("path", 1024)],
    ),
    // Sequencer v3 (ADR-2405).
    c(
        "sequencer.spatial_voices",
        r#"{ "all": true }"#,
        &[
            "bad_entity",
            "bad_setting",
            "no_player",
            "several_players",
            "unknown_player",
        ],
        &[],
    ),
    c(
        "sequencer.sub_loops",
        r#"{ "time": 1.5 }"#,
        &[
            "bad_entity",
            "bad_setting",
            "no_player",
            "seq_invalid",
            "seq_loop_too_deep",
            "several_players",
            "unknown_player",
        ],
        &[],
    ),
    // Sequence subtitles (ADR-3334).
    c(
        "sequencer.subtitles",
        r#"{}"#,
        &["bad_entity", "no_player", "several_players", "unknown_player"],
        &[],
    ),
    c(
        "sequencer.subtitle_settings",
        r#"{ "burn_in": true }"#,
        &["bad_setting"],
        &[],
    ),
    c(
        "sequencer.rename_binding",
        r#"{ "from": "hero", "to": "guard" }"#,
        &[
            "bad_entity",
            "bad_name",
            "no_player",
            "seq_binding_empty",
            "seq_binding_in_use",
            "seq_binding_same",
            "seq_binding_table_in_use",
            "seq_binding_unknown",
            "seq_section_out_of_range",
            "several_players",
            "unknown_player",
        ],
        &[],
    ), // Take recorder (ADR-2637, book/agents/sequence-take-recorder.md).
    c(
        "sequence.record_start",
        r#"{ "bindings": [{ "name": "camera", "camera": true }], "countdown": 30 }"#,
        &[
            "bad_entity",
            "bad_setting",
            "take_bad_binding",
            "take_bad_channel",
            "take_bad_tolerance",
            "take_busy",
            "take_no_bindings",
            "take_too_many",
            "take_unsaved",
            "unknown_entity",
        ],
        &[
            range("countdown", 0.0, 100_000.0),
            range("fps", 0.0, 1000.0),
            items("bindings", 256),
        ],
    ),
    c(
        "configurator.contract_check",
        r#"{ "document": { "schema": "jewelry.build/2" }, "interface": "build" }"#,
        &["F0003"],
        &[],
    ),
    c(
        "configurator.contract_schema",
        r#"{ "interface": "build" }"#,
        &[],
        &[],
    ),
    c(
        "configurator.open_product",
        r#"{ "product_key": "house-a/p0001", "root": "/var/lib/jewelry/out", "snapshot_id": "2026-11-04-000000000000", "library_version": "1", "kits": ["kits/shared/shared-basic/kit.json"], "tenant_id": "shop:example-shop", "tenant_houses": ["house-a"] }"#,
        &[
            "configurator_bad_document",
            "configurator_bad_path",
            "configurator_contract",
            "configurator_duplicate",
            "configurator_house_not_allowed",
            "configurator_io",
            "configurator_missing_file",
            "configurator_not_modelled",
            "configurator_not_orderable",
            "configurator_wrong_product",
        ],
        &[],
    ),
    c("configurator.options", r#"{}"#, &["configurator_not_open"], &[]),
    c(
        "configurator.set_pick",
        r#"{ "group": "Material", "value": "Metal B", "adjust": false }"#,
        &[
            "configurator_not_open",
            "configurator_not_sold",
            "configurator_pick_required",
            "configurator_pick_shape",
            "configurator_unknown_group",
            "configurator_unknown_value",
            "configurator_value_unavailable",
        ],
        &[],
    ),
    c(
        "configurator.build",
        r#"{ "wear_preset": "default", "output_gamut": "srgb" }"#,
        &[
            "configurator_build_invalid",
            "configurator_no_recipe",
            "configurator_not_open",
            "configurator_unknown_wear",
        ],
        &[],
    ),
    c(
        "configurator.resolve",
        r#"{ "picks": { "Material": "Metal A" } }"#,
        &["configurator_not_open"],
        &[],
    ),
    c(
        "viewer.view_simulate",
        r#"{ "view_range": { "tilt_max_deg": 30 }, "events": [{ "down": { "id": 1, "x": 100, "y": 100, "t": 0 } }, { "move": { "id": 1, "x": 400, "y": 100, "t": 16 } }, { "up": { "id": 1, "t": 300 } }, { "settle": true }] }"#,
        &[
            "view_bad_event",
            "view_range_bad_axis",
            "view_range_bad_camera",
            "view_range_bad_pan",
            "view_range_bad_rock",
            "view_range_bad_spin",
            "view_range_bad_tilt",
            "view_range_bad_value",
            "view_range_bad_zoom",
            "view_too_many_events",
        ],
        &[],
    ),
    c(
        "viewer.pack_verify",
        r#"{ "dir": "packages/standin-round-prong-end" }"#,
        &[],
        &[],
    ),
    c("viewer.capabilities", r#"{}"#, &[], &[]),
    heavy(
        "viewer.render_still",
        r#"{ "width": 256, "height": 256, "materials": { "stone": { "kind": "gem", "tint": [0.2, 0.3, 0.9] } }, "view": { "tilt_deg": 10.0 } }"#,
        &[
            "F0003",
            "viewer_bad_env",
            "viewer_bad_material",
            "viewer_bad_package",
            "viewer_bad_size",
            "viewer_bad_value",
            "viewer_env_unreadable",
            "viewer_no_adapter",
            "viewer_render_failed",
            "viewer_unknown_field",
            "viewer_write_failed",
        ],
        &[],
    ),
    c(
        "viewer.env_info",
        r#"{ "path": "studio.renv" }"#,
        &["viewer_env_unreadable"],
        &[],
    ),
    c("looks.list", r#"{}"#, &[], &[]),
    c(
        "looks.material",
        r#"{ "material_id": "diamond-white" }"#,
        &[
            "looks_material_missing_field",
            "looks_material_not_drawable",
            "looks_material_unknown",
            "looks_missing_param",
        ],
        &[],
    ),
    c(
        "looks.cut",
        r#"{ "cut_type": "round_brilliant", "width_mm": 3.0 }"#,
        &[
            "looks_bad_size",
            "looks_bad_value",
            "looks_material_missing_field",
            "looks_material_not_drawable",
            "looks_material_unknown_cut",
            "looks_missing_param",
            "looks_unknown_cut",
        ],
        &[],
    ),
    heavy(
        "looks.render_board",
        r#"{ "width": 96, "height": 60, "tilt_deg": 22.0 }"#,
        &[
            "F0003",
            "looks_bad_size",
            "looks_bad_value",
            "looks_no_adapter",
            "looks_render_failed",
            "looks_unknown_field",
            "looks_write_failed",
        ],
        &[],
    ),
    // Ambience that matches the picture (ADR-2442): F0013 without audio.
    c("audio.ambience", r#"{}"#, &["F0013"], &[]),
    c(
        "audio.set_ambience",
        r#"{ "preset": "forest", "layers": [{ "name": "wind", "sound": "amb/wind_loop" }] }"#,
        &["F0013", "ambience_unknown_drive", "ambience_unknown_preset"],
        &[
            range("calm_m_per_s", 0.0, 40.0),
            range("attack_secs", 0.0, 30.0),
            range("release_secs", 0.0, 60.0),
            range("volume_db", -60.0, 12.0),
            range("wind_override_m_per_s", -100.0, 100.0),
            items("layers", 32),
        ],
    ),
    c("audio.ambient_spots", r#"{}"#, &["F0013"], &[]),
    c(
        "audio.set_ambient_spot",
        r#"{ "position": [30, 2, -12], "preset": "birds", "sounds": ["amb/bird_a", "amb/bird_b", "amb/bird_c"] }"#,
        &[
            "F0003",
            "F0013",
            "ambience_unknown_kind",
            "ambience_unknown_preset",
        ],
        &[
            range("volume_db", -80.0, 12.0),
            range("min_distance", 0.0, 100000.0),
            range("max_distance", 0.001, 100000.0),
            range("radius_m", 0.0, 10000.0),
            range("height_m", 0.0, 1000.0),
            items("sounds", 64),
        ],
    ),
    c(
        "audio.probe_ambience",
        r#"{ "listener": [0, 1.7, 0], "position": [40, 0, 0], "preset": "water", "occlusion": 0.5 }"#,
        &[
            "F0003",
            "F0013",
            "ambience_unknown_kind",
            "ambience_unknown_preset",
        ],
        &[
            range("occlusion", 0.0, 1.0),
            range("max_distance", 0.001, 100000.0),
        ],
    ),
    c("audio.footsteps", r#"{}"#, &["F0013"], &[]),
    c(
        "audio.set_footsteps",
        r#"{ "sets": { "grass": { "sounds": ["fs/grass_1", "fs/grass_2", "fs/grass_3", "fs/grass_4"] } }, "layer_surfaces": { "Meadow": "grass" }, "default_surface": "grass" }"#,
        &["F0013"],
        &[
            range("walk_speed_m_per_s", 0.1, 20.0),
            range("reference_weight_kg", 1.0, 100000.0),
            range("max_distance", 0.1, 1000.0),
        ],
    ),
    c(
        "audio.footstep",
        r#"{ "position": [0, 0, 0], "surface": "grass", "speed_m_per_s": 3.0, "weight_kg": 90 }"#,
        &["F0003", "F0013", "footstep_no_set"],
        &[
            range("speed_m_per_s", 0.0, 100.0),
            range("weight_kg", 0.1, 100000.0),
        ],
    ),
    // Font subsets (ADR-2697): what the last cook did to the project's fonts.
    c(
        "assets.font_subset",
        r#"{ "font": "assets/fonts/ui.ttf" }"#,
        &[
            "F0016",
            "font_subset_bad_param",
            "font_subset_bad_report",
            "font_subset_no_report",
            "font_subset_unknown_font",
        ],
        &[],
    ),
    // Texture-set materials (spec 22 T2.14, ADR-3320): F0016 for a missing folder, F0003 for a
    // failed write (F0002, universal, covers a folder escaping the project).
    // The asset id manifest `.assetids.ron` (ADR-8460): ids of sources not in version control.
    c(
        "assets.ids_export",
        r#"{ "out": "asset_ids.assetids.ron" }"#,
        &[
            "asset_ids_bad_meta",
            "asset_ids_write_failed",
            "path_outside_project",
        ],
        &[],
    ),
    c(
        "assets.ids_import",
        r#"{ "file": "asset_ids.assetids.ron" }"#,
        &[
            "asset_id_conflict",
            "asset_ids_invalid",
            "asset_ids_unreadable",
            "asset_ids_write_failed",
            "path_outside_project",
        ],
        &[],
    ),
    // The asset path redirect table `assets/.redirects.ron` (ADR-14445).
    c(
        "assets.redirects",
        r#"{ "to": "assets/rock.png" }"#,
        &["redirects_invalid"],
        &[],
    ),
    c(
        "assets.remove_redirect",
        r#"{ "from": "assets/old/rock.png" }"#,
        &["redirects_invalid", "redirects_write_failed"],
        &[],
    ),
    // The media catalog `config/media_catalog.ron` (ADR-16868).
    c(
        "assets.media_list",
        r#"{ "all": false, "limit": 200 }"#,
        &[
            "media_catalog_invalid",
            "media_catalog_unreadable",
            "media_path_refused",
        ],
        &[],
    ),
    c(
        "assets.media_scan",
        r#"{ "folders": ["assets/art", "assets/audio"] }"#,
        &[
            "media_catalog_busy",
            "media_catalog_invalid",
            "media_catalog_unreadable",
            "media_path_refused",
            "media_write_failed",
        ],
        &[],
    ),
    c(
        "assets.media_relink",
        r#"{ "path": "assets/art/rock.png", "to": "assets/props/rock.png", "dry_run": true }"#,
        &[
            "media_catalog_busy",
            "media_catalog_invalid",
            "media_catalog_unreadable",
            "media_not_missing",
            "media_path_refused",
            "media_target_unknown",
            "media_unknown",
            "media_write_failed",
            "redirects_invalid",
        ],
        &[],
    ),
    c(
        "assets.media_forget",
        r#"{ "path": "assets/art/rock.png" }"#,
        &[
            "media_catalog_busy",
            "media_catalog_invalid",
            "media_catalog_unreadable",
            "media_not_missing",
            "media_path_refused",
            "media_unknown",
            "media_write_failed",
        ],
        &[],
    ),
    c(
        "assets.texture_sets",
        r#"{ "folder": "assets/textures/rocks", "write": true }"#,
        &["F0003", "F0016"],
        &[],
    ),
    // Voxel far proxies (ADR-2445): F0016 for an unknown asset, no AssetServer or no cooked
    // proxy, F0013 for a proxy that does not read.
    c(
        "assets.voxel_far",
        r#"{ "asset": "assets/trees/oak.gltf#voxels/Oak/primitive_0", "viewport_height": 1440 }"#,
        &[
            "F0013",
            "F0016",
            "voxel_far_bad_param",
            "voxel_far_invalid",
            "voxel_far_not_cooked",
            "voxel_far_old_version",
            "voxel_far_unreadable",
        ],
        &[
            range("viewport_height", 1.0, 16384.0),
            range("fov_y", 0.01, 3.1),
            range("threshold_px", 0.01, 1024.0),
            bytes("asset", 4096),
        ],
    ),
    // Stochastic many-light sampling (ADR-2470): F0003 without a runtime renderer.
    c(
        "render.set_many_light_sampling",
        r#"{ "mode": "debug", "view": "estimate", "initial_candidates": 16 }"#,
        &["F0003"],
        &[
            range("initial_candidates", 1.0, 64.0),
            range("spatial_taps", 0.0, 8.0),
            range("spatial_radius_px", 1.0, 64.0),
            range("trace_steps", 0.0, 64.0),
        ],
    ),
    heavy(
        "render.many_light_stats",
        r#"{ "reference": false }"#,
        &[],
        &[
            range("lights", 1.0, 2000.0),
            range("seeds", 2.0, 64.0),
            range("frames", 1.0, 8.0),
        ],
    ),
    c(
        "ragdoll.state",
        r#"{ "entity": 4294967310 }"#,
        &["F0003", "ragdoll_not_found"],
        &[],
    ),
    c(
        "ragdoll.active_set",
        r#"{ "entity": 4294967310, "strength": { "arms": 0.5 }, "gains": [{ "joint": "spine", "kp": 300.0, "kd": 30.0 }] }"#,
        &[
            "F0003",
            "ragdoll_bad_gain",
            "ragdoll_bad_recovery",
            "ragdoll_bad_strength",
            "ragdoll_not_found",
            "ragdoll_unknown_joint",
        ],
        &[],
    ),
    c("render.ssr_stats", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_ssr_cost",
        r#"{ "probe": false, "bound": "off" }"#,
        &[],
        &[],
    ),
    c(
        "fluid.set_solids",
        r#"{ "id": 1, "solids": [{ "shape": "box", "center": [0.3, 0.1, 0.05], "half_extents": [0.03, 0.08, 0.2], "velocity": [0.5, 0, 0] }] }"#,
        &["F0003"],
        &[items("solids", 64)],
    ),
    c("fluid.solids", r#"{ "id": 1 }"#, &["F0003"], &[]),
    // What the voxel far levels add to bridged mesh entities (ADR-2655).
    c("render.voxel_far_stats", r#"{}"#, &[], &[]),
    // The net_relevance gizmo group (ADR-2665).
    c(
        "net.relevance_gizmos",
        r#"{ "limit": 10 }"#,
        &["net_relevance_gizmos_unavailable"],
        &[],
    ),
    // The shared cook cache (book/agents/cook-cache.md, ADR-2612).
    c(
        "cook.cache_stats",
        r#"{ "platform": "linux", "scan": false }"#,
        &["shared_cache_config_invalid"],
        &[bytes("platform", 32)],
    ),
    // Import folder rules (book/agents/import-rules.md, ADR-3321).
    c(
        "assets.import_rules",
        r#"{ "path": "assets/props/crate.gltf" }"#,
        &["invalid_config", "meta_settings_invalid"],
        &[],
    ),
    // Player accessibility assists (ADR-2646).
    c(
        "input.assists",
        r#"{ "set": { "Crouch": { "mode": "toggle" } } }"#,
        &[
            "input_assist_bad_params",
            "input_assist_bad_value",
            "input_assist_unknown_action",
        ],
        &[],
    ),
    c(
        "input.haptics",
        r#"{ "rumble_scale": 0.5 }"#,
        &["input_haptics_bad_params", "input_haptics_bad_scale"],
        &[range("rumble_scale", 0.0, 1.0)],
    ),
    c(
        "input.joysticks",
        r#"{ "raw_for_mapped": true }"#,
        &["input_joysticks_bad_params", "input_joysticks_no_input"],
        &[],
    ),
    c(
        "audio.mono",
        r#"{ "enabled": true }"#,
        &["audio_mono_bad_params"],
        &[],
    ),
    c(
        "render.color_vision",
        r#"{ "mode": "simulate", "deficiency": "deuteranopia" }"#,
        &[
            "color_vision_bad_deficiency",
            "color_vision_bad_mode",
            "color_vision_bad_params",
            "color_vision_bad_severity",
        ],
        &[range("severity", 0.0, 1.0)],
    ),
    c(
        "render.set_baked_gi_brick_probe",
        r#"{ "on": true }"#,
        &["F0003"],
        &[],
    ),
    c(
        "ui.format_preview",
        r#"{ "kind": "number", "locale": "de-DE", "value": 1234.5, "options": { "style": "currency", "currency": "EUR" } }"#,
        &["format_bad_option", "format_bad_pattern", "format_bad_value"],
        &[items("items", 256)],
    ),
    // Signed content manifests (book/agents/content-trust.md, ADR-2710).
    c(
        "content.update",
        r#"{ "base_url": "http://127.0.0.1:9/game" }"#,
        &[
            "bad_params",
            "chunk_base_mismatch",
            "chunk_in_use",
            "content_manifest_rollback",
            "content_signature_invalid",
            "content_signature_missing",
            "manifest_missing",
            "source_not_supported",
            "source_unreachable",
        ],
        &[bytes("base_url", 4096)],
    ),
    c(
        "content.adopt_dlc",
        r#"{ "chunk": "hats", "base_url": "http://127.0.0.1:9/game" }"#,
        &[
            "bad_params",
            "chunk_in_use",
            "content_signature_invalid",
            "content_signature_missing",
            "io",
            "manifest_missing",
            "source_not_supported",
            "source_unreachable",
        ],
        &[bytes("chunk", 64), bytes("base_url", 4096)],
    ),
    c("render.frame_work", r#"{}"#, &[], &[]),
    // Trailers (book/agents/trailers.md, ADR-3281).
    c("physics.trailers", r#"{ "entity": 4294967310 }"#, &["F0003"], &[]),
    c(
        "physics.trailer_couple",
        r#"{ "trailer": 4294967310, "tow": 4294967309 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "physics.trailer_uncouple",
        r#"{ "trailer": 4294967310 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "physics.trailer_config_check",
        r#"{ "ron": "(format_version: 1, name: \"box trailer\", config: ())" }"#,
        &[],
        &[],
    ),
    // The froxel fog's sun-shadow lookup (ADR-3122): F0003 when the app has no `FogSunShadowProbe`.
    c(
        "render.fog_shadow",
        r#"{ "point": [0.0, 2.0, 0.0] }"#,
        &["F0003"],
        &[],
    ),
    // Wheel surface effects (ADR-3274).
    c(
        "vfx.vehicle_fx",
        r#"{}"#,
        &["F0016", "no_vehicle_fx", "unknown_field"],
        &[],
    ),
    c(
        "vfx.vehicle_fx_set",
        r#"{ "spacing": 0.5, "max_stamps": 64, "default_surface": "gravel" }"#,
        &[
            "F0016",
            "invalid_value",
            "no_vehicle_fx",
            "unknown_field",
            "unknown_surface",
        ],
        &[
            range("spacing", 0.05, 5.0),
            range("max_turn", 0.01, 1.0),
            range("smoke_slip_threshold", 0.01, 0.95),
            range("skid_slip_threshold", 0.01, 2.0),
            range("min_speed", 0.0, 20.0),
            range("mark_lifetime_s", 0.5, 3600.0),
            range("max_stamps", 0.0, 8192.0),
            range("effect_scale", 0.0, 2.0),
        ],
    ),
    // Networked rigid bodies (book/agents/net-bodies.md, ADR-2902): F0002 with data.reason
    // (net_bodies_not_installed, limit_out_of_range).
    c(
        "net.bodies",
        r#"{ "limit": 8 }"#,
        &[],
        &[range("limit", 0.0, 10000.0)],
    ),
    // Reusable .ui.ron components (ADR-3147).
    c("ui.components", r#"{}"#, &[], &[]),
    // Contact-scale calibration opt-ins (ADR-3202): F0003 without RenderSettings.
    c("render.get_contact_calibration", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_contact_calibration",
        r#"{ "horizon_ao": true }"#,
        &["F0003"],
        &[],
    ),
    // Fixed-wing aircraft (book/agents/aircraft.md, ADR-3374).
    c("physics.aircraft", r#"{ "entity": 4294967310 }"#, &["F0003"], &[]),
    c(
        "physics.aircraft_input",
        r#"{ "entity": 4294967310, "throttle": 1.0, "pitch": 0.2, "brakes": 0.0 }"#,
        &["F0003"],
        // Controls are clamped to their ranges by the handler; the wind is bounded here.
        &[range("wind", -1000.0, 1000.0)],
    ),
    c(
        "physics.aircraft_trim",
        r#"{ "entity": 4294967310, "speed": 50.0, "altitude": 1000.0 }"#,
        &[
            "F0003",
            "aircraft_invalid_config",
            "aircraft_no_surfaces",
            "aircraft_parse",
            "aircraft_too_many_parts",
            "aircraft_trim_failed",
            "aircraft_trim_invalid_target",
            "aircraft_trim_unreachable",
            "aircraft_version",
        ],
        &[bytes("ron", 1 << 20)],
    ),
    c(
        "physics.aircraft_config_check",
        r#"{ "ron": "(format_version: 2, name: \"trainer\", config: ())" }"#,
        &[
            "aircraft_invalid_config",
            "aircraft_no_surfaces",
            "aircraft_parse",
            "aircraft_too_many_parts",
            "aircraft_version",
        ],
        &[bytes("ron", 1 << 20)],
    ),
    c(
        "physics.aero_shell",
        r#"{ "entity": 4294967310, "limit": 16 }"#,
        &["F0003", "aero_shell_none"],
        &[range("limit", 0.0, 256.0)],
    ),
    c(
        "physics.aero_shell_set",
        r#"{ "entity": 4294967310, "source": "shell" }"#,
        &[
            "F0003",
            "aero_shell_bad_index",
            "aero_shell_degenerate",
            "aero_shell_empty",
            "aero_shell_non_finite",
            "aero_shell_none",
            "aero_shell_not_dynamic",
            "aero_shell_open_surface",
            "aero_shell_plugin_missing",
            "aero_shell_too_many_triangles",
            "aero_shell_unknown_shape",
            "aero_shell_unsupported_shape",
            "aircraft_invalid_config",
            "aircraft_no_surfaces",
        ],
        &[],
    ),
    c(
        "vehicle_ai.drive_to",
        r#"{ "entity": 4294967310, "lane": 2, "distance": 40.0 }"#,
        &[
            "vehicle_ai_bad_param",
            "vehicle_ai_no_chassis",
            "vehicle_ai_no_lane_graph",
            "vehicle_ai_no_route",
            "vehicle_ai_not_a_vehicle",
            "vehicle_ai_off_lanes",
            "vehicle_ai_route_too_long",
            "vehicle_ai_unknown_lane",
        ],
        &[],
    ),
    c(
        "vehicle_ai.status",
        r#"{ "entity": 4294967310 }"#,
        &["vehicle_ai_no_driver"],
        &[],
    ),
    c(
        "vehicle_ai.set_params",
        r#"{ "entity": 4294967310, "max_speed": 12.0, "time_headway": 1.5 }"#,
        &["vehicle_ai_bad_param", "vehicle_ai_not_a_vehicle"],
        &[],
    ),
    c(
        "vehicle_ai.stop",
        r#"{ "entity": 4294967310 }"#,
        &["vehicle_ai_no_driver", "vehicle_ai_not_a_vehicle"],
        &[],
    ),
    c(
        "ragdoll.push",
        r#"{ "entity": 4294967310, "impulse": [0.0, 0.0, -40.0] }"#,
        &[
            "F0003",
            "ragdoll_bad_impulse",
            "ragdoll_not_built",
            "ragdoll_not_found",
            "ragdoll_unknown_joint",
        ],
        &[],
    ),
    c(
        "ai.statetree_validate",
        r#"{ "path": "assets/ai/guard.statetree.ron" }"#,
        &[],
        &[],
    ),
    c(
        "ai.statetree_edit",
        r#"{ "path": "assets/ai/guard.statetree.ron", "create": true, "save": false, "ops": [ { "op": "add_state", "name": "Root" }, { "op": "add_state", "name": "Idle", "parent": "Root" } ] }"#,
        &[],
        &[items("ops", 512)],
    ),
    c(
        "render.save_local_captures",
        r#"{ "file": "maps/hall.fcap" }"#,
        &["F0003"],
        &[],
    ),
    c(
        "render.load_local_captures",
        r#"{ "file": "maps/hall.fcap" }"#,
        &["F0003"],
        &[],
    ),
    c("render.get_capture_bake", r#"{}"#, &["F0003"], &[]),
    c("render.restir_gi", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_restir_gi",
        r#"{ "enabled": true, "temporal": true, "spatial_taps": 4, "history_cap": 30 }"#,
        &["F0003"],
        &[
            range("spatial_taps", 0.0, 8.0),
            range("history_cap", 1.0, 500.0),
            range("confidence_divisor", 2.0, 16.0),
            range("confidence_passes", 0.0, 6.0),
        ],
    ),
    // Secondary rigid debris spawn cap (book/agents/destruction-debris.md, ADR-3929).
    c(
        "physics.debris_budget",
        r#"{ "per_break": 4, "per_frame": 6, "reset_frame": false, "break_id": 1, "count": 3 }"#,
        &["F0003", "debris_budget_bad_cap"],
        &[],
    ),
    // Vehicle audio (book/agents/vehicle-audio.md, ADR-3271).
    c("audio.vehicle_audio", r#"{}"#, &[], &[]),
    c(
        "audio.vehicle_audio_set",
        r#"{ "entity": 4294967297, "preset": "placeholder", "budget": { "full_vehicles": 3 } }"#,
        &[
            "F0003",
            "vehicle_audio_no_plugin",
            "vehicle_audio_not_vehicle",
            "vehicle_audio_parse",
            "vehicle_audio_unknown_preset",
            "vehicle_audio_value",
            "vehicle_audio_version",
        ],
        &[bytes("ron", 262_144)],
    ),
    c(
        "audio.vehicle_audio_probe",
        r#"{ "preset": "placeholder_turbo", "rpm": 4200, "load": 0.8, "boost": 0.6, "slip_angle_deg": 9, "speed": 20, "surface": "gravel" }"#,
        &[
            "vehicle_audio_parse",
            "vehicle_audio_unknown_preset",
            "vehicle_audio_value",
            "vehicle_audio_version",
        ],
        &[
            range("rpm", 0.0, 30000.0),
            range("load", 0.0, 1.0),
            range("throttle", 0.0, 1.0),
            range("boost", 0.0, 1.0),
            range("slip_angle_deg", -90.0, 90.0),
            range("slip_ratio", -10.0, 10.0),
            range("speed", 0.0, 1000.0),
            bytes("ron", 262_144),
        ],
    ),
    // Still-cell sleep (ADR-3949). The length check is fluid_sleep_bad_grid.
    c(
        "fluid.sleep_mask",
        r#"{ "nx": 2, "ny": 2, "nz": 2, "k": 3, "epsilon": 0.001, "speeds": [0, 0, 0, 0, 0, 0, 0, 0] }"#,
        &["fluid_sleep_bad_grid"],
        &[
            range("nx", 1.0, 4096.0),
            range("ny", 1.0, 4096.0),
            range("nz", 1.0, 4096.0),
            range("k", 0.0, 1_000_000.0),
            range("epsilon", 0.0, 1_000_000.0),
            items("speeds", 262_144),
            items("still", 262_144),
        ],
    ),
    // Two-wheel balance (book/agents/bike.md, ADR-4017). No range limits: a non-finite steer is
    // the handler's `bike_bad_input`, not the gate's F0002.
    c(
        "physics.bike_step",
        r#"{ "dt": 0.016666668, "steer": 0.08, "speed": 8.0, "drive": 0.0, "front_ray": 0.3, "rear_ray": 0.3 }"#,
        &["bike_bad_input"],
        &[],
    ),
    c("physics.bike_state", r#"{}"#, &[], &[]),
    // Physics backend selection (book/agents/physics-backend.md, ADR-14796).
    c("physics.backend", r#"{}"#, &[], &[]),
    // Start-up work and the idle ledger (ADR-2987).
    c("app.startup_work", r#"{}"#, &[], &[]),
    c(
        "memory.idle_ledger",
        r#"{ "frames": 120 }"#,
        &["idle_ledger_not_installed", "idle_ledger_running"],
        &[range("frames", 1.0, 100_000.0)],
    ),
    // Host battery and AC supply (book/agents/platform-power.md, ADR-3997).
    c(
        "platform.power_state",
        r#"{}"#,
        &["power_unavailable"],
        &[bytes("dir", 4096)],
    ),
    // Primary window and virtual file system (book/agents/window-and-vfs.md, ADR-7232).
    c("window.get", r#"{}"#, &["window_none"], &[]),
    c(
        "window.set",
        r#"{ "title": "Arena", "width": 1280, "height": 720 }"#,
        &["window_none", "window_size_invalid", "window_value_unknown"],
        &[bytes("title", 4096)],
    ),
    c("vfs.mounts", r#"{}"#, &["vfs_none"], &[]),
    c(
        "vfs.exists",
        r#"{ "path": "assets://config/net.ron" }"#,
        &["vfs_none", "vfs_path_invalid"],
        &[bytes("path", 4096)],
    ),
    c(
        "vfs.list",
        r#"{ "path": "assets://" }"#,
        &[
            "vfs_io",
            "vfs_none",
            "vfs_not_found",
            "vfs_not_mounted",
            "vfs_path_invalid",
        ],
        &[bytes("path", 4096)],
    ),
    c(
        "vfs.read",
        r#"{ "path": "assets://config/net.ron", "max_bytes": 4096 }"#,
        &[
            "vfs_io",
            "vfs_none",
            "vfs_not_found",
            "vfs_not_mounted",
            "vfs_path_invalid",
        ],
        &[bytes("path", 4096)],
    ),
    c(
        "vfs.mount_pak",
        r#"{ "mount": "assets", "pak": "content/base.fpak" }"#,
        &["vfs_none", "vfs_pak_open", "vfs_path_invalid", "vfs_unsupported"],
        &[bytes("pak", 4096)],
    ),
    // Assets pushed into a launched game (book/agents/asset-push.md, ADR-7836). `data` is base64 of
    // at most 16 MiB: (16 MiB / 3 + 1) * 4 characters.
    c(
        "assets.push",
        r#"{ "asset": "0d7c1f6e-2b9a-4c3e-8f51-6a2d9e4b7c10", "data": "eA==" }"#,
        &[
            "push_bad_data",
            "push_bad_path",
            "push_io",
            "push_no_server",
            "push_no_target",
            "push_shader_invalid",
            "push_too_large",
            "push_unknown_asset",
        ],
        &[
            bytes("data", 22_369_624),
            bytes("asset", 4096),
            bytes("source", 4096),
            bytes("shader", 128),
        ],
    ),
    c(
        "renderer.minspec_explain",
        r#"{ "profile": "pascal" }"#,
        &["minspec_profile_unknown"],
        &[],
    ),
    // A walker's band and support over a cooked world geometry (book/agents/world-geometry-queries.md, ADR-8323).
    heavy(
        "geometry.body_probe",
        r#"{ "cooked": "maps/demo.meshlayers", "feet": [0.0, 0.0, 0.0], "radius": 0.35, "height": 1.85, "step_up": 0.55, "step_down": 0.55 }"#,
        &[
            "body_probe_bad_params",
            "body_probe_bad_point",
            "body_probe_corrupt",
            "body_probe_unreadable",
        ],
        &[bytes("cooked", 4096)],
    ),
    // QUIC datagram counters (book/agents/net-quic.md, ADR-3970).
    c("net.quic_status", r#"{}"#, &["quic_bad_params"], &[]),
    // Relay allocations, caps and refusals (book/agents/net-relay.md, ADR-8183).
    c(
        "net.relay_status",
        r#"{}"#,
        &["relay_bad_params", "relay_unknown"],
        &[],
    ),
    // Playtest telemetry recorder and summary (book/agents/net-playtest-telemetry.md, ADR-16174).
    c(
        "net.telemetry_start",
        r#"{"folder":"saved/playtest","label":"soak"}"#,
        &[
            "path_outside_project",
            "telemetry_bad_params",
            "telemetry_no_recorder",
        ],
        &[],
    ),
    c(
        "net.telemetry_stop",
        r#"{}"#,
        &["telemetry_bad_params", "telemetry_no_recorder"],
        &[],
    ),
    c(
        "net.telemetry_flush",
        r#"{}"#,
        &[
            "telemetry_bad_params",
            "telemetry_no_recorder",
            "telemetry_not_running",
        ],
        &[],
    ),
    c(
        "net.telemetry_status",
        r#"{}"#,
        &["telemetry_bad_params", "telemetry_no_recorder"],
        &[],
    ),
    c(
        "net.telemetry_summary",
        r#"{"folder":"saved/playtest"}"#,
        &[
            "path_outside_project",
            "telemetry_bad_params",
            "telemetry_folder_unreadable",
        ],
        &[],
    ),
    // Port mapping, port-forward self-check and capacity (book/agents/net-host-check.md, ADR-8370).
    c(
        "net.host_check",
        r#"{}"#,
        &["host_check_bad_params", "host_check_unknown"],
        &[],
    ),
    // The self-hosted lobby hub (book/agents/net-lobby-hub.md, ADR-8559).
    c(
        "lobby.hub_status",
        r#"{}"#,
        &["hub_bad_params", "hub_unknown"],
        &[],
    ),
    // Join brokering and player identity on the hub (book/agents/net-lobby-hub-join.md, ADR-8607).
    c(
        "lobby.hub_join_status",
        r#"{}"#,
        &["hub_bad_params", "hub_unknown"],
        &[],
    ),
    // Fan-out and request-policy load on the hub (book/agents/net-lobby-hub-load.md, ADR-11065).
    c("lobby.hub_load", r#"{}"#, &["hub_bad_params", "hub_unknown"], &[]),
    // Photosensitivity check (book/agents/seeing.md, ADR-3804). fps and frames stay out of
    // Limit::Range so a bad value keeps its own code instead of the universal F0002.
    heavy(
        "seeing.flash_check",
        r#"{ "dir": "frames", "fps": 30 }"#,
        &[
            "F0003",
            "F0011",
            "F0015",
            "bad_png",
            "dir_not_found",
            "empty_frame",
            "fps_out_of_range",
            "frame_size_mismatch",
            "frame_too_large",
            "frames_out_of_range",
            "geometry_out_of_range",
            "no_frames",
            "time_not_monotonic",
            "too_many_frames",
            "too_many_pending",
        ],
        &[bytes("dir", 4096)],
    ),
    // Cluster residency (ADR-3118): F0003 without a runtime renderer.
    c("render.get_visbuffer_residency", r#"{}"#, &[], &[]),
    c(
        "render.set_visbuffer_residency",
        r#"{ "tier": "deck", "upload_bytes_per_frame": 4194304 }"#,
        &["F0003"],
        &[bytes("tier", 64)],
    ),
    c(
        "seeing.capture_plate",
        r#"{ "shot": { "name": "wide_noon", "camera": { "eye": [0, 2, 8], "target": [0, 1, 0] }, "time_of_day": { "hour": 12 }, "width": 1280, "height": 720 }, "out": "plates" }"#,
        &["F0003", "F0011", "F0018"],
        &[],
    ),
    c(
        "render.set_reference_overlay",
        r#"{ "mode": "wipe", "path": "plates/reference.png", "split": 0.5 }"#,
        &["F0003", "F0011"],
        &[],
    ),
    // WAV cue points stored in the file (book/agents/audio.md, ADR-4632).
    c(
        "audio.cues",
        r#"{ "path": "audio/marks.wav" }"#,
        &[
            "F0003",
            "wav_cue_not_riff",
            "wav_cue_not_wave",
            "wav_cue_truncated",
            "wav_cue_unreadable",
        ],
        &[bytes("path", 4096)],
    ),
    // Marker sheet CSV (ADR-4597). `.seq.ron` version unchanged.
    c(
        "sequencer.marker_sheet",
        r#"{ "op": "export" }"#,
        &[
            "bad_entity",
            "bad_setting",
            "no_player",
            "seq_marker_csv",
            "several_players",
            "unknown_player",
        ],
        &[],
    ),
    // The aerial perspective's interior volumes (ADR-4757): stable lowercase errors when the host is missing.
    c(
        "render.aerial_interiors",
        r#"{ "direction": [1.0, 0.0, 0.0], "distance": 100.0 }"#,
        &["aerial_frame_missing", "invalid_aerial_ray"],
        &[],
    ),
    c(
        "render.set_aerial_interiors",
        r#"{ "enabled": false }"#,
        &["aerial_renderer_missing", "invalid_aerial_enabled"],
        &[],
    ),
    // The direct BRDF's energy model (ADR-2632): process-wide, no resource needed.
    c("render.brdf_energy", r#"{}"#, &[], &[]),
    c(
        "render.set_brdf_energy",
        r#"{ "mode": "legacy" }"#,
        &["brdf_energy_bad_mode"],
        &[],
    ),
    // The frame's shading normal and roughness AOVs (ADR-2951): two extra frames.
    heavy(
        "seeing.frame_aov",
        r#"{ "width": 640, "height": 360, "aov": "normal" }"#,
        &[
            "frame_aov_no_device",
            "frame_aov_no_frame",
            "frame_aov_render_failed",
        ],
        &[range("width", 16.0, 4096.0), range("height", 16.0, 4096.0)],
    ),
    // The MaterialX importer's report (book/agents/materialx-import.md, ADR-3341).
    c(
        "import.materialx_report",
        r#"{ "path": "assets/materials/wood.mtlx" }"#,
        &[
            "materialx_importer_unavailable",
            "mtlx_cycle",
            "mtlx_io",
            "mtlx_limit",
            "mtlx_no_material",
            "mtlx_not_materialx",
            "mtlx_not_utf8",
            "mtlx_parse",
            "mtlx_settings",
            "mtlx_structure",
            "mtlx_too_large",
            "mtlx_unsupported_shader",
            "mtlx_version",
            "mtlx_wrong_extension",
        ],
        &[bytes("path", 1024)],
    ),
    // Pak update diffs (book/agents/content-chunks.md § Shipping updates, spec 22 T2.14, ADR-3322).
    heavy(
        "assets.pak_diff",
        r#"{ "old": "dist/linux/old/content", "new": "dist/linux/new/content" }"#,
        &[
            "pak_diff_invalid_chunk_size",
            "pak_diff_no_paks",
            "pak_diff_report",
            "pak_diff_unreadable",
        ],
        &[bytes("old", 4096), bytes("new", 4096)],
    ),
    // Contact sounds from physics (ADR-3270).
    c("audio.impacts", r#"{}"#, &["F0013"], &[]),
    c(
        "audio.impact_probe",
        r#"{ "a": "wood", "b": "concrete", "impulse_ns": 4.0, "normal_speed_m_s": 3.0 }"#,
        &[
            "impactbank_name",
            "impactbank_parse",
            "impactbank_sounds",
            "impactbank_value",
            "impactbank_version",
            "impacts_bad_param",
            "impacts_no_bank",
            "impacts_no_set",
        ],
        &[
            range("impulse_ns", 0.0, 1.0e6),
            range("normal_speed_m_s", 0.0, 1.0e4),
            range("slip_m_s", 0.0, 1.0e4),
            range("rolling_speed_m_s", 0.0, 1.0e4),
            range("normal_force_n", 0.0, 1.0e9),
        ],
    ),
    c(
        "audio.impacts_set",
        r#"{ "ron": "(format_version: 1, materials: { \"wood\": (impacts: [\"wood_1\", \"wood_2\"]) })", "seed": 7 }"#,
        &[
            "F0013",
            "impactbank_name",
            "impactbank_parse",
            "impactbank_sounds",
            "impactbank_value",
            "impactbank_version",
            "impacts_bad_param",
            "impacts_no_bank",
        ],
        &[],
    ),
    // Gameplay force fields (ADR-3348): F0003 for a missing entity; refusals are lowercase `reason`s in the
    // result (book/agents/physics-fields.md), like physics.time_of_impact.
    c("physics.fields", r#"{}"#, &["F0003"], &[]),
    c(
        "physics.field_set",
        r#"{ "kind": { "type": "directional", "vector": [0, 20, 0] }, "volume": { "type": "box", "half_extents": [2, 4, 2] }, "position": [0, 4, 0] }"#,
        &["F0003"],
        &[],
    ),
    c(
        "physics.field_probe",
        r#"{ "point": [1, 0, 0], "mass": 2 }"#,
        &[],
        &[],
    ),
    c(
        "render.vis_lod_hysteresis",
        r#"{}"#,
        &[
            "vis_lod_hysteresis_bad_band",
            "vis_lod_hysteresis_bad_params",
            "vis_lod_hysteresis_no_renderer",
        ],
        &[],
    ),
    // Sight acquire and lose cones (book/agents/perception-hysteresis.md, ADR-4586).
    c(
        "ai.perception_hysteresis",
        r#"{ "entity": 4294967296, "sight_lose_radius": 14.0 }"#,
        &["F0003", "ai_perception_unavailable", "perception_bad_hysteresis"],
        &[],
    ),
    // Cooked terrain tile counts and bcn/astc (ADR-5294).
    c(
        "assets.terrain_tiles",
        r#"{ "asset": "assets/textures/terrain.layers.ron" }"#,
        &[
            "F0016",
            "terrain_tiles_bad_index",
            "terrain_tiles_bad_param",
            "terrain_tiles_missing",
            "terrain_tiles_not_terrain",
            "terrain_tiles_unreadable",
        ],
        &[bytes("asset", 4096)],
    ),
    c(
        "sequence.record_stop",
        r#"{ "sequence": "cinematics/intro.seq.ron", "at": 0.0 }"#,
        &[
            "bad_setting",
            "take_bad_path",
            "take_empty",
            "take_invalid",
            "take_io",
            "take_not_recording",
            "take_numbers_exhausted",
            "take_source_invalid",
        ],
        &[],
    ),
    c("sequence.record_state", r#"{}"#, &[], &[]),
    // The cutscene flow (ADR-2948).
    c(
        "cutscene.start",
        r#"{ "letterbox": 0.1, "skip": { "hold_secs": 0.5, "fade_secs": 0.3 } }"#,
        &[
            "bad_entity",
            "cutscene_bad_settings",
            "cutscene_no_player",
            "cutscene_running",
            "cutscene_several",
        ],
        &[],
    ),
    c(
        "cutscene.skip",
        r#"{}"#,
        &[
            "bad_entity",
            "cutscene_not_running",
            "cutscene_several",
            "cutscene_skip_disabled",
        ],
        &[],
    ),
    c(
        "cutscene.stop",
        r#"{}"#,
        &["bad_entity", "cutscene_not_running", "cutscene_several"],
        &[],
    ),
    c(
        "cutscene.state",
        r#"{}"#,
        &["bad_entity", "cutscene_no_player", "cutscene_several"],
        &[],
    ),
    // The network recorder and replay player (ADR-3021).
    c(
        "net.replay_record_start",
        r#"{ "path": "match.netdemo", "ring_seconds": 30, "ring_bytes": 16777216, "view": "everything", "keyframe_s": 5, "max_bytes": 1073741824, "max_seconds": 3600, "level": "arena", "overwrite": false }"#,
        &[
            "net_not_running",
            "net_not_server",
            "netdemo_exists",
            "netdemo_io",
            "recorder_busy",
            "recorder_config_invalid",
            "recorder_view_conflict",
            "recorder_view_invalid",
        ],
        &[],
    ),
    c(
        "net.replay_record_stop",
        r#"{ "target": "both" }"#,
        &[
            "net_not_running",
            "netdemo_exists",
            "netdemo_io",
            "netdemo_set_invalid",
            "netdemo_set_write",
            "recorder_config_invalid",
            "recorder_idle",
            "ring_idle",
        ],
        &[],
    ),
    c(
        "net.replay_ring_export",
        r#"{ "path": "killcam.netdemo", "seconds": 10, "overwrite": false }"#,
        &[
            "net_not_running",
            "netdemo_exists",
            "netdemo_io",
            "recorder_config_invalid",
            "ring_empty",
            "ring_idle",
        ],
        &[],
    ),
    c(
        "net.replay_open",
        r#"{ "path": "match.netdemo", "paused": false, "interpolate": true }"#,
        &[
            "net_not_running",
            "netdemo_corrupt",
            "netdemo_io",
            "netdemo_not_a_demo",
            "netdemo_protocol_mismatch",
            "netdemo_session_active",
            "netdemo_set_invalid",
            "netdemo_set_parse",
            "netdemo_set_version",
            "netdemo_truncated",
            "netdemo_version",
        ],
        &[],
    ),
    c(
        "net.replay_seek",
        r#"{ "tick": 600 }"#,
        &["net_not_running", "replay_closed", "replay_seek_range"],
        &[],
    ),
    c(
        "net.replay_play",
        r#"{ "playing": true, "speed": 2.0, "follow": 12, "local_player": 12, "scrub_bar": true }"#,
        &["net_not_running", "replay_closed", "replay_scrub_bar_missing"],
        &[],
    ),
    c(
        "net.replay_close",
        r#"{}"#,
        &["net_not_running", "replay_closed"],
        &[],
    ),
    c("net.replay_state", r#"{}"#, &["net_not_running"], &[]),
    // The camera body and the startled bird (ADR-1502): F0003 without the host's plugin or a
    // loaded camera path.
    c("camera_body.get", r#"{}"#, &["F0003"], &[]),
    c(
        "camera_body.set",
        r#"{ "spec": { "wake": { "gain": 0.15 } } }"#,
        &[],
        &[],
    ),
    c(
        "camera_body.wake",
        r#"{ "points": [[0.0, 0.5, 2.0]] }"#,
        &["F0003"],
        &[],
    ),
    c(
        "camera_body.proximity",
        r#"{ "radius_m": 20.0 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "camera_body.clearance",
        r#"{ "clearance_m": 5.0 }"#,
        &["F0003"],
        &[],
    ),
    c("camera_body.lift_path", r#"{ "dry_run": true }"#, &["F0003"], &[]),
    c(
        "bird.spawn",
        r#"{ "spec": { "name": "crow", "position": [0.0, 0.0, 0.0], "species": "crow" } }"#,
        &["F0003"],
        &[],
    ),
    c("bird.list", r#"{}"#, &["F0003"], &[]),
    c("bird.remove", r#"{ "name": "crow" }"#, &["F0003"], &[]),
    c(
        "bird.trigger",
        r#"{ "spec": { "name": "crow", "position": [0.0, 0.0, 0.0] } }"#,
        &["F0003"],
        &[],
    ),
    c(
        "bird.place_on_path",
        r#"{ "time_s": 2.0, "right_m": 4.0 }"#,
        &["F0003"],
        &[],
    ),
    // The sun's specular as a disc (ADR-3190): the render profile's field.
    c("render.sun_specular_disc", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_sun_specular_disc",
        r#"{ "enabled": false }"#,
        &["F0003", "sun_specular_disc_bad_enabled"],
        &[],
    ),
    // Forest flythrough (ADR-1503): F0003 without a ForestFlight (or its query, or an unknown class).
    c(
        "terrain.forest_query",
        r#"{ "box_min": [-20, 0, -20], "box_max": [20, 200, 20] }"#,
        &["F0003"],
        &[
            range("box_min", -1000000.0, 1000000.0),
            range("box_max", -1000000.0, 1000000.0),
            range("from", -1000000.0, 1000000.0),
            range("to", -1000000.0, 1000000.0),
            range("radius", 0.0, 1000.0),
            range("limit", 1.0, 20000.0),
            items("classes", 64),
        ],
    ),
    heavy(
        "terrain.forest_corridor",
        r#"{ "points": [[-100, 60, 0], [100, 60, 0]], "clearance_m": 2.0 }"#,
        &["F0003"],
        &[
            range("points", -1000000.0, 1000000.0),
            items("points", 20000),
            items("times", 20000),
            range("clearance_m", 0.0, 200.0),
            range("ground_clearance_m", 0.0, 200.0),
            range("search_m", 0.0, 200.0),
            items("classes", 64),
        ],
    ),
    heavy(
        "terrain.forest_carve",
        r#"{ "points": [[-100, 60, 0], [100, 60, 0]], "clearance_m": 2.0 }"#,
        &["F0003"],
        &[
            range("points", -1000000.0, 1000000.0),
            items("points", 20000),
            items("times", 20000),
            range("clearance_m", 0.0, 200.0),
            range("ground_clearance_m", 0.0, 200.0),
            range("search_m", 0.0, 200.0),
            items("classes", 64),
        ],
    ),
    c(
        "terrain.forest_flight",
        r#"{ "speed_m_s": 100.0 }"#,
        &["F0003"],
        &[
            range("speed_m_s", 0.0, 10000.0),
            range("fps", 1.0, 1000.0),
            range("height_px", 1.0, 100000.0),
            range("fov_deg", 1.0, 170.0),
        ],
    ),
    c(
        "terrain.set_forest_flight",
        r#"{ "motion": true, "sway": true }"#,
        &["F0003"],
        &[range("fps", 1.0, 1000.0), range("pop_threshold_px", 0.0, 10000.0)],
    ),
    // Quarter-resolution screen-space GI gather (book/agents/dynamic-gi.md, ADR-3964).
    // The example clears the override so a coverage call cannot leave quarter on.
    c("render.get_ssgi_gather", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_ssgi_gather",
        r#"{ "step": 2 }"#,
        &["F0003", "ssgi_gather_bad_step"],
        &[],
    ),
    // Rect and tube stand-ins on tiers with no emitter budget (ADR-3247): the render profile's field.
    c("render.area_light_fallback", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_area_light_fallback",
        r#"{ "enabled": false }"#,
        &["F0003", "area_light_fallback_bad_enabled"],
        &[],
    ),
    // Every sized light through the LTC tables (ADR-3247): the render profile's field.
    c("render.sized_light_ltc", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_sized_light_ltc",
        r#"{ "enabled": false }"#,
        &["F0003", "sized_light_ltc_bad_enabled"],
        &[],
    ),
    // The host memory budget override (ADR-7891).
    c(
        "render.set_host_budget",
        r#"{ "cpu_mesh_bytes": 67108864 }"#,
        &["host_budget_bad_params"],
        &[],
    ),
    // One past the cap (1_048_577) reaches the handler so it can answer
    // procgen_fingerprint_overflow. A longer list is refused here and is not mixed.
    heavy(
        "procgen.fingerprint",
        r#"{ "records": [ { "node": 1, "instance": 0, "position_mm": [1000, 0, -250], "yaw_mdeg": 90000 } ] }"#,
        &["procgen_fingerprint_bad_params", "procgen_fingerprint_overflow"],
        &[items("records", 1_048_577)],
    ),
    // Convolution, time stretch and ambience files (book/agents/audio-convolution.md, ADR-2721).
    c(
        "audio.bus_effects",
        r#"{ "bus": "Reverb" }"#,
        &["F0003", "F0013"],
        &[bytes("bus", 256)],
    ),
    c(
        "audio.bus_effect_set",
        r#"{ "bus": "Reverb", "index": 0, "ir": "hall", "ir_path": "audio/ir/hall.wav", "predelay_secs": 0.02, "fade_secs": 0.25 }"#,
        &[
            "F0003",
            "F0013",
            "convolver_busy",
            "ir_channels",
            "ir_empty",
            "ir_non_finite",
            "ir_sample_rate",
            "ir_silent",
            "ir_tier_disabled",
            "ir_too_long",
            "ir_truncated",
            "ir_unreadable",
        ],
        &[
            bytes("bus", 256),
            bytes("ir", 256),
            bytes("ir_path", 4096),
            bytes("tier", 16),
            range("index", 0.0, 64.0),
            range("predelay_secs", 0.0, 0.5),
            range("fade_secs", 0.0, 10.0),
            range("mix", 0.0, 1.0),
        ],
    ),
    c("audio.convolution_stats", r#"{}"#, &["F0013"], &[]),
    c(
        "audio.ambience_play",
        r#"{ "path": "audio/glade.ambience.ron", "seed": 7 }"#,
        &[
            "F0003",
            "F0013",
            "ambience_invalid",
            "ambience_parse",
            "ambience_unreadable",
            "ambience_version",
        ],
        &[bytes("path", 4096), bytes("text", 1_048_576)],
    ),
    c(
        "audio.ambience_stop",
        r#"{ "name": "glade" }"#,
        &["F0013", "ambience_not_playing"],
        &[bytes("name", 256)],
    ),
    c("audio.ambience_list", r#"{}"#, &["F0013"], &[]),
    heavy(
        "audio.time_stretch_probe",
        r#"{ "rate": 0.75, "hz": 440.0, "secs": 1.0 }"#,
        &["F0013", "stretch_rate", "stretch_voice_not_found"],
        &[
            range("rate", 0.0, 8.0),
            range("hz", 20.0, 8000.0),
            range("secs", 0.1, 4.0),
        ],
    ),
    // Video sections (ADR-2862).
    c(
        "sequencer.video_sections",
        r#"{}"#,
        &["bad_entity", "no_player", "several_players", "unknown_player"],
        &[],
    ),
    c("render.ambient_life", r#"{}"#, &[], &[]),
    c(
        "render.set_ambient_life",
        r#"{ "enabled": true, "season": "summer", "density_scale": 1.0 }"#,
        &[],
        &[range("density_scale", 0.0, 4.0)],
    ),
    c(
        "render.set_ambient_birds",
        r#"{ "position": [0.0, 0.0, -40.0], "preset": "flock", "call_sounds": ["bird_call"] }"#,
        &[],
        &[
            range("position", -10000000.0, 10000000.0),
            range("count", 1.0, 64.0),
            range("radius_m", 2.0, 2000.0),
            range("height_m", 1.0, 2000.0),
            range("wingspan_m", 0.05, 4.0),
            range("speed_m_per_s", 1.0, 40.0),
            items("call_sounds", 16),
        ],
    ),
    // Loaded stream cells for one peer (book/agents/stream-cell-relevance.md, ADR-4011).
    // Universal F0002 carries data.reason: net_not_server, peer_unknown,
    // stream_cell_filter_off or stream_not_enabled.
    c("stream.cell_relevance", r#"{ "peer": 1 }"#, &[], &[]),
    // Alpha-coverage mips and channel-pack recipes (ADR-3090).
    c(
        "assets.texture_coverage",
        r#"{ "asset": "assets/trees/leaves.png", "cutoff": 0.5 }"#,
        &[
            "F0016",
            "texture_coverage_bad_param",
            "texture_coverage_not_texture",
            "texture_coverage_undecodable",
        ],
        &[],
    ),
    c(
        "assets.texpack_dry_run",
        r#"{ "path": "assets/rocks/rock_orm.texpack.ron" }"#,
        &["texpack_dry_run_bad_param"],
        &[],
    ),
    // Skid-steer tracks (book/agents/vehicle-track.md, ADR-4629).
    c(
        "physics.track_step",
        r#"{ "dt": 0.015625, "steps": 1, "left_throttle": 1.0, "right_throttle": 1.0 }"#,
        &["track_bad_input"],
        &[range("dt", 1e-6, 1.0), range("steps", 1.0, 10_000.0)],
    ),
    c(
        "physics.track_state",
        r#"{ "left_speed": 4.0, "right_speed": 0.0 }"#,
        &["track_bad_input"],
        &[],
    ),
    // Scene-wide VFX significance (ADR-3275).
    c(
        "vfx.significance",
        r#"{ "limit": 64 }"#,
        &["F0016"],
        &[range("limit", 1.0, 1000.0)],
    ),
    c(
        "vfx.significance_set",
        r#"{ "tier": "Low", "priority": { "system": "smoke", "value": 4.0 } }"#,
        &["F0003", "F0016"],
        &[],
    ), // Scatter gameplay colliders (ADR-8029).
    heavy(
        "terrain.scatter_colliders",
        r#"{ "path": "maps/arena.scatter.ron", "anchor": [0.0, 0.0], "default_extent": { "footprint": [1.0, 1.0], "height": 1.5 } }"#,
        &[
            "F0003",
            "scatter_colliders_authored",
            "scatter_colliders_extent",
            "scatter_colliders_place",
            "scatter_rules_invalid",
            "scatter_rules_read",
        ],
        &[bytes("path", 1024), range("limit", 0.0, 4096.0)],
    ),
    c(
        "input.glyph",
        r#"{ "action": "Jump", "device": "xbox" }"#,
        &["input_glyph_bad_params", "input_glyph_unknown"],
        &[],
    ),
    // What the runtime UI keeps from gameplay this frame (book/agents/ui-input.md, ADR-9450).
    c("ui.pointer_gate", r#"{}"#, &["ui_pointer_gate_bad_params"], &[]),
    // Parametric audio patches (book/agents/audio-patch.md, ADR-7226).
    c("audio.patch_state", r#"{}"#, &["F0013"], &[]),
    c(
        "audio.patch_trigger",
        r#"{ "id": 1, "layer": "horn" }"#,
        &["F0013", "patch_not_one_shot", "patch_unknown"],
        &[range("id", 0.0, 9_007_199_254_740_991.0), bytes("layer", 256)],
    ),
    // The DSP graph's modulation runtime (book/agents/dsp-graph.md, ADR-10768).
    c("audio.dsp_state", r#"{}"#, &["F0013"], &[]),
    c(
        "audio.dsp_set",
        r#"{ "name": "speed", "value": 12.5 }"#,
        &["F0013", "dsp_bad_value", "dsp_unknown_modulator"],
        &[bytes("name", 64)],
    ),
    // Motion synthesis from a motion database (book/agents/motion-synthesis.md, ADR-10991): every
    // refusal is F0002 with a bracketed reason.
    c(
        "anim.synthesize",
        r#"{ "database": "anim/hero.motiondb.ron", "path": [{ "t": 0, "position": [0, 0] }, { "t": 4, "position": [0, 6] }], "name": "walk_line" }"#,
        &[],
        &[items("path", 4096), items("poses", 256), bytes("name", 128)],
    ),
    heavy(
        "anim.synthesize_preview",
        r#"{ "database": "anim/hero.motiondb.ron", "path": [{ "t": 0, "position": [0, 0] }, { "t": 4, "position": [0, 6] }], "poses": [{ "t": 2, "tag": "crouch" }] }"#,
        &[],
        &[items("path", 4096), items("poses", 256), bytes("name", 128)],
    ),
    // What the last frame drew on screen (ADR-7200): F0003 when the camera entity is not a camera
    // (a bad limit or camera id is the universal F0002).
    c("render.visible_entities", r#"{ "limit": 16 }"#, &["F0003"], &[]),
    heavy(
        "gen.mesh",
        r#"{ "recipe": { "shape": { "box": { "size": [2.0, 1.0, 1.0], "bevel": { "width": 0.05, "segments": 2 } } }, "ops": [ { "uv_box": { "scale": 0.5 } } ] } }"#,
        &[
            "gen_bevel_too_wide",
            "gen_cap_not_closed",
            "gen_invalid_input",
            "gen_invalid_recipe",
            "gen_too_large",
        ],
        &[],
    ),
    heavy(
        "gen.contour",
        r#"{ "grid": { "origin": [0.0, 0.0], "cell": 1.0, "width": 1, "height": 1, "samples": [0.0, 0.0, 1.0, 1.0] }, "levels": [0.5] }"#,
        &["gen_invalid_input", "gen_invalid_recipe", "gen_too_large"],
        &[],
    ),
    // Indoor cells and portals (ADR-7586, book/agents/viscells.md): the write refuses a bad
    // viscells.ron with its code; F0003 when debug_draw has no renderer.
    c("render.viscells", r#"{ "geometry": false }"#, &[], &[]),
    c(
        "render.set_viscells",
        r#"{ "cull": true, "debug_draw": false }"#,
        &[
            "F0003",
            "viscells_bad_box",
            "viscells_cell_no_bounds",
            "viscells_duplicate_cell",
            "viscells_outdoor_bounds",
            "viscells_outdoor_not_zero",
            "viscells_parse",
            "viscells_portal_not_convex",
            "viscells_portal_not_finite",
            "viscells_portal_not_planar",
            "viscells_portal_not_quad",
            "viscells_self_portal",
            "viscells_too_many",
            "viscells_unknown_cell",
            "viscells_version_newer",
            "viscells_version_zero",
        ],
        &[bytes("text", 4194304)],
    ),
    heavy(
        "gen.texture",
        r#"{ "recipe": { "width": 256, "height": 256, "source": { "noise": { "kind": "gradient", "seed": 7, "cells": 4, "octaves": 5, "tile": true } }, "ops": [ { "levels": { "in_low": 0.3, "in_high": 0.7 } } ], "format": "r16" } }"#,
        &[
            "gen_bevel_too_wide",
            "gen_cap_not_closed",
            "gen_invalid_input",
            "gen_invalid_recipe",
            "gen_too_large",
        ],
        &[],
    ),
    heavy(
        "gen.heightfield",
        r#"{ "recipe": { "width": 129, "height": 129, "spacing": 2.0, "ops": [ { "noise": { "noise": { "kind": "gradient", "seed": 1, "octaves": 5 }, "amplitude": 40 } }, { "erode": { "iterations": 20, "talus": 0.7 } } ] } }"#,
        &["gen_invalid_input", "gen_invalid_recipe", "gen_too_large"],
        &[],
    ),
    heavy(
        "gen.visual_clamp",
        r#"{ "visual": { "width": 65, "height": 65, "spacing": 1.25, "ops": [ { "noise": { "noise": { "kind": "value", "seed": 2, "octaves": 3 }, "amplitude": 2 } } ] }, "sim": { "width": 17, "height": 17, "spacing": 5.0 } }"#,
        &[
            "gen_invalid_input",
            "gen_invalid_recipe",
            "gen_too_large",
            "op_bad_grid",
            "op_bad_param",
            "op_non_finite",
        ],
        &[],
    ),
    c(
        "ui.inspect_events",
        r#"{ "node": 4294967310 }"#,
        &[
            "ui_bad_param",
            "ui_node_ambiguous",
            "ui_node_not_found",
            "ui_node_required",
        ],
        &[],
    ),
    c(
        "ui.set_live_style",
        r#"{ "node": 4294967310, "field": "style.flex_grow", "value": 2.0 }"#,
        &[
            "ui_bad_param",
            "ui_live_field",
            "ui_live_value",
            "ui_node_ambiguous",
            "ui_node_not_found",
            "ui_node_required",
        ],
        &[
            Limit::Bytes {
                param: "field",
                max: 128,
            },
            Limit::Bytes {
                param: "value",
                max: 65_536,
            },
        ],
    ),
    // The editor's Game tabs (ADR-7831): a frame from the renderer or a FrameFeed, and mute.
    c(
        "play.frame",
        r#"{ "max_width": 640, "max_height": 360 }"#,
        &["play_frame_no_source"],
        &[
            range("max_width", 16.0, 3840.0),
            range("max_height", 16.0, 3840.0),
        ],
    ),
    c("play.mute", r#"{ "muted": true }"#, &[], &[]),
    c(
        "audio.announce",
        r#"{ "bank": "callout", "line_id": 1 }"#,
        &[
            "audio_announce_bad_line",
            "audio_announce_bad_params",
            "audio_announce_no_audio",
            "audio_announce_unknown_bank",
        ],
        &[Limit::Bytes {
            param: "bank",
            max: 128,
        }],
    ),
    // Lockstep ECS snapshots (ADR-8527): F0003 without a lockstep registration; restore is F0013 in release
    // builds (bad parameters are the universal F0002); the lowercase codes are on book/agents/desync-hash-ecs.md.
    c("sim.lockstep_snapshot", "{}", &["F0003"], &[]),
    c(
        "sim.lockstep_restore",
        r#"{ "bytes": "00" }"#,
        &["F0003", "F0013"],
        &[],
    ),
    // The lockstep walker on a flat floor (book/agents/det-walker.md).
    heavy(
        "detsim.walker_simulate",
        r#"{ "steps": 120, "inputs": [{ "move_z": -1.0, "ticks": 60 }, { "jump": true }] }"#,
        &[
            "character_bad_dt",
            "character_bad_input",
            "character_bad_params",
            "character_bad_result",
            "character_bad_state",
            "walker_bad_inputs",
            "walker_bad_params",
            "walker_bad_steps",
            "walker_bad_world",
        ],
        &[range("steps", 1.0, 100_000.0), items("inputs", 4096)],
    ),
    c(
        "nav.raycast",
        r#"{ "from": [-5, 0, 0], "to": [5, 0, 0], "extents": [2, 2, 2] }"#,
        &["F0003"],
        &[],
    ),
    c(
        "nav.random_point",
        r#"{ "seed": 7, "count": 16, "center": [0, 0, 0], "radius": 5, "reachable_only": true }"#,
        &["F0003"],
        &[range("count", 1.0, 4096.0)],
    ),
    c(
        "nav.crowd_set_stuck",
        r#"{ "window_steps": 60, "min_progress_m": 0.5 }"#,
        &["F0003"],
        &[range("window_steps", 0.0, 4_294_967_295.0)],
    ),
    c(
        "nav.crowd_set_air_control",
        r#"{ "enabled": true, "acceleration": 6, "max_speed": 6 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "nav.crowd_set_air_input",
        r#"{ "id": 0, "input": [0, 0, 1] }"#,
        &["F0003"],
        &[],
    ),
    // Match rules core (ADR-8102, book/agents/match-rules.md): `match_rules_unavailable` without the
    // MatchRules resource, the rules' own `match_*` codes for a refused input or objective, F0002 for
    // a malformed parameter.
    c("rules.match_get", r#"{}"#, &["match_rules_unavailable"], &[]),
    c(
        "rules.match_setup",
        r#"{ "settings": { "flow": { "start_delay_ticks": 180 }, "objectives": { "capture_limit": 3 } }, "playlist": [{ "map_id": "harbor", "mode": "ctf" }], "between": true }"#,
        // The ruleset_* codes come from the `ruleset` parameter (ADR-8694).
        &[
            "match_phase_settings",
            "match_race_settings",
            "match_shrink_zone_settings",
            "match_victory_settings",
            "match_wave_settings",
            "ruleset_cycle",
            "ruleset_depth",
            "ruleset_invalid",
            "ruleset_option_kind",
            "ruleset_option_range",
            "ruleset_option_unknown",
            "ruleset_unknown",
        ],
        &[items("playlist", 1024), range("no_repeat_last", 0.0, 255.0)],
    ),
    c(
        "rules.match_input",
        r#"{ "input": { "input": "ready", "team": 1, "slot": 0 } }"#,
        &[
            "match_already_paused",
            "match_join_queue_full",
            "match_join_team",
            "match_live",
            "match_no_join_ask",
            "match_not_between",
            "match_not_paused",
            "match_not_permitted",
            "match_pause_budget",
            "match_ready_to_start",
            "match_rules_unavailable",
            "match_seat_bad",
            "match_seat_limit",
            "match_seat_missing",
            "match_surrender_cooldown",
            "match_surrender_off",
            "match_unpause_held",
            "pause_already",
            "pause_budget_count",
            "pause_budget_time",
            "pause_countdown_locked",
            "pause_countdown_running",
            "pause_no_players",
            "pause_no_recipient",
            "pause_no_right",
            "pause_not_paused",
            "pause_not_recipient",
            "pause_policy_off",
            "pause_rate_limited",
            "pause_request_cooldown",
            "pause_request_open",
            "pause_request_unknown",
            "pause_requests_full",
            "pause_resume_denied",
            "pause_too_soon",
            "pause_vote_cast",
            "pause_vote_none",
        ],
        &[items("inputs", 1024)],
    ),
    c(
        "rules.match_objective",
        r#"{ "place_flags": { "teams": [1, 2], "offset": 120.0 } }"#,
        &[
            "match_flag_exists",
            "match_flag_team",
            "match_hill_exists",
            "match_objective_cap",
            "match_objective_id",
            "match_rules_unavailable",
            "match_zone_settings",
            "match_zone_unknown",
        ],
        &[],
    ),
    c(
        "rules.match_step",
        r#"{ "steps": 60, "units": [{ "id": 7, "team": 1, "position": [0.0, 0.0, 0.0] }] }"#,
        &["match_rules_unavailable"],
        &[
            range("steps", 1.0, 100000.0),
            items("units", 4096),
            items("return_zones", 64),
        ],
    ),
    c(
        "rules.end_stats",
        r#"{ "note_kill": { "tick": 10, "killer_team": 1, "victim_team": 2 } }"#,
        &["match_not_permitted", "match_rules_unavailable"],
        &[items("players", 256)],
    ),
    c(
        "rules.series",
        r#"{ "length": 3 }"#,
        &[
            "lives_range",
            "match_not_permitted",
            "match_rules_unavailable",
            "series_length",
        ],
        &[],
    ),
    c(
        "rules.vote_cast",
        r#"{ "voter": 256, "option": 0 }"#,
        &[
            "match_not_permitted",
            "match_rules_unavailable",
            "vote_bad_option",
            "vote_closed",
        ],
        &[],
    ),
    c("rules.vote_status", r#"{}"#, &["match_rules_unavailable"], &[]),
    heavy(
        "terrain.inspect_source",
        r#"{"path":"terrain/source.json"}"#,
        &[
            "F0003",
            "height_io_bad_format",
            "height_io_decode",
            "height_io_read",
            "height_source_allocation",
            "height_source_limit_bytes",
            "height_source_limit_depth",
            "height_source_limit_metadata",
            "height_source_limit_samples",
            "terrain_raster_mask",
            "terrain_raster_missing_data",
            "terrain_raster_transform",
            "terrain_raster_version",
            "terrain_tiles_bounds",
            "terrain_tiles_dimensions",
            "terrain_tiles_gap",
            "terrain_tiles_limit",
            "terrain_tiles_mapping",
            "terrain_tiles_misregistered",
            "terrain_tiles_overlap",
            "terrain_tiles_path",
            "terrain_tiles_seam",
            "terrain_tiles_version",
        ],
        &[bytes("path", 1024)],
    ),
    heavy(
        "terrain.bake_overview",
        r#"{"path":"terrain/source.json","output":"previews/terrain.png"}"#,
        &[
            "F0003",
            "height_io_bad_format",
            "height_io_decode",
            "height_io_read",
            "height_io_write",
            "height_source_allocation",
            "height_source_limit_bytes",
            "height_source_limit_depth",
            "height_source_limit_metadata",
            "height_source_limit_samples",
            "terrain_raster_mask",
            "terrain_raster_missing_data",
            "terrain_raster_transform",
            "terrain_raster_version",
        ],
        &[bytes("path", 1024), bytes("output", 1024)],
    ),
    // Lockstep desync rows (ADR-8080): F0003 without a DesyncHashPlugin; the parameter codes are in the
    // message and on book/agents/desync-hash-ecs.md.
    c("sim.desync_rows", r#"{ "count": 8 }"#, &["F0003"], &[]),
    c("render.scene_hold", r#"{}"#, &["F0003"], &[]),
    c("render.set_scene_hold", r#"{"on": true}"#, &["F0003"], &[]),
    // What the gameplay pause holds (ADR-10105): F0003 without a Time resource.
    c("play.freeze_state", r#"{}"#, &["F0003"], &[]),
    // Frame caps per app state and the dynamic-resolution hold (ADR-7889).
    c("app.pacing", r#"{}"#, &[], &[]),
    c(
        "app.set_pacing_state",
        r#"{ "state": "menu", "caps": { "menu": 60, "loading": 60, "paused": 30 } }"#,
        &["pacing_bad_cap", "pacing_unknown_state"],
        &[],
    ),
    c("render.dynres", r#"{}"#, &[], &[]),
    // Present timestamps for frame pacing (ADR-14604).
    c("render.present_times", r#"{}"#, &[], &[]),
    // The runtime renderer's per-frame load budget (ADR-7884).
    c(
        "render.load_budget",
        r#"{}"#,
        &["load_budget_renderer_missing"],
        &[],
    ),
    c(
        "render.set_load_budget",
        r#"{ "upload_bytes_per_frame": 67108864, "new_pipelines_per_frame": 8, "late": "defer" }"#,
        &["load_budget_bad_param", "load_budget_renderer_missing"],
        &[],
    ),
    // Limits and counters of the listeners (book/agents/transport-limits.md, ADR-16022).
    c("agent.transport", "{}", &[], &[]),
    // UDP socket buffers and DSCP EF (book/agents/net-socket-buffers.md, ADR-7998).
    // The ceiling is `regia_net::MAX_SOCKET_BUFFER_BYTES` (64 MiB).
    c(
        "net.socket_buffers",
        r#"{ "recv_bytes": 65536, "send_bytes": 65536, "dscp_ef": true }"#,
        &["socket_buffers_bad_params", "socket_buffers_bind"],
        &[
            range("recv_bytes", 1.0, regia_net::MAX_SOCKET_BUFFER_BYTES as f64),
            range("send_bytes", 1.0, regia_net::MAX_SOCKET_BUFFER_BYTES as f64),
        ],
    ),
    heavy(
        "diagnostics.report_sources",
        r#"{}"#,
        &["report_sources_invalid_payload", "report_sources_unauthorized"],
        &[],
    ),
    c(
        "terrain.unit_view",
        r#"{ "team": 1, "viewer": [0.0, 2.0, 0.0], "viewer_underground": false, "units": [{ "id": 2, "team": 2, "pos": [1.0, 2.0, 0.0], "underground": true, "entrance": false }] }"#,
        &["unit_view_bad"],
        &[items("units", 4096)],
    ),
    heavy(
        "editor.asset_library",
        r#"{"action":"list"}"#,
        &[
            "editor_not_running",
            "library_busy",
            "library_io",
            "library_no_project",
            "library_package",
            "library_params",
            "library_path",
            "library_unconfigured",
        ],
        &[bytes("action", 8), bytes("entry", 36), bytes("path", 4096)],
    ),
    c(
        "editor.viewport_overlays",
        r#"{"action":"get","pane":"perspective"}"#,
        &[
            "F0003",
            "editor_not_running",
            "viewport_overlay_invalid",
            "viewport_overlay_preset_missing",
            "viewport_overlay_read_only",
            "viewport_overlay_saved_invalid",
        ],
        &[],
    ),
    c("assets.access_trace", r#"{ "limit": 64 }"#, &[], &[]),
    c(
        "ai.team_knowledge",
        r#"{ "team": 0 }"#,
        &["ai_perception_unavailable", "unknown_team"],
        &[],
    ),
    c(
        "ai.senses",
        r#"{ "name": "scent" }"#,
        &["ai_perception_unavailable", "unknown_sense"],
        &[],
    ),
    c(
        "sim_bridge.presentation_stats",
        "{}",
        &["presentation_physics_unavailable"],
        &[],
    ),
    // Render seam of open mesh-layer mouths (ADR-8291, spec 26 § 2a.11).
    c(
        "terrain.seam_report",
        r#"{ "hole": "north_mouth", "pass": "main" }"#,
        &["hole_not_filled", "unknown_hole"],
        &[bytes("hole", 64), bytes("pass", 16)],
    ),
    // Per-class delivery contract (ADR-8401). A wrong up axis is a finding, not one of these codes.
    c(
        "assets.check_contract",
        r#"{ "contract_ron": "(format_version:1,class_name:\"prop\",scale:(meters_per_unit:1.0,identity_tolerance:0.001),axes:(up:pos_y,forward:pos_z),origin:(ground_offset_m:0.0,ground_tolerance_m:0.05,coarse_floor_rise_m:0.25,center_fraction:0.1),lod:(required:[\"lod0\"],budget_lod:\"lod0\",lod0_min_triangles:1,lod0_max_triangles:100000,chain:[\"lod0\"],require_decreasing:true))", "observation": { "node_scales": [[1.0, 1.0, 1.0]], "authored_up": "pos_y", "bounds_min": [-0.5, 0.0, -0.5], "bounds_max": [0.5, 1.0, 0.5], "bounds_present": true, "coarse_lod": false, "lod_triangles": { "lod0": 12 } } }"#,
        &[
            "bad_contract",
            "contract_invalid",
            "contract_parse",
            "contract_version_newer",
            "observation_invalid",
        ],
        &[bytes("contract_ron", 1_048_576)],
    ),
    c("anim.node_drivers", r#"{"entity":1}"#, &["F0003"], &[]),
    // The host's keyed draws without entities (ADR-8087): a bad limit is the universal F0002.
    c(
        "render.draw_list",
        r#"{ "limit": 16 }"#,
        &[],
        &[range("limit", 0.0, 4096.0)],
    ),
    heavy(
        "package.parity",
        r#"{"dev_trace":"D","dev_root":"DR","package_trace":"P","package_root":"PR"}"#,
        &[
            "parity_bad_params",
            "parity_image_invalid",
            "parity_image_missing",
            "parity_image_size",
            "parity_not_a_directory",
            "parity_trace_missing",
            "player_rules_invalid",
        ],
        &[
            bytes("dev_trace", 4096),
            bytes("dev_root", 4096),
            bytes("package_root", 4096),
            bytes("package_trace", 4096),
            bytes("dev_stills", 4096),
            bytes("package_stills", 4096),
            bytes("player_bin", 4096),
            bytes("dev_bin", 4096),
            items("rules", 4096),
            range("threshold", 0.0, 1.0),
        ],
    ),
    heavy(
        "logs.perf_gate",
        r#"{"logs":["{\"target\":\"regia::summary\",\"phase\":\"play\",\"map\":\"map_a\",\"res_class\":\"1080p\",\"tier\":\"HIGH\",\"frames\":[{\"frame_ms\":16.6}]}"],"thresholds":"[classes.\"1080p\".HIGH.default]\nfps_min = 60.0\nframe_ms_p99_max = 33.0\n","regression_pct":10}"#,
        &[
            "logs_perf_gate_baseline",
            "logs_perf_gate_input",
            "logs_perf_gate_thresholds",
        ],
        &[
            bytes("thresholds", 1_048_576),
            bytes("baseline", 8_388_608),
            items("logs", 64),
        ],
    ),
    heavy(
        "logs.triage",
        r#"{"bundles":[{"name":"sample","files":{"sample.jsonl":"{\"t_ms\":0,\"target\":\"app::start\"}\n"}}]}"#,
        &[
            "logs_triage_empty",
            "logs_triage_input",
            "logs_triage_limit",
            "logs_triage_overlap",
            "logs_triage_path",
            "logs_triage_range",
            "logs_triage_settings",
        ],
        &[items("bundles", 4096), items("project_markers", 64)],
    ),
    // Vertex-cluster far LOD (ADR-8464, book/agents/cluster-lod.md): F0003 for a missing entity,
    // the `cluster_lod_*` codes for a piece the grid cannot use or a switch size out of order.
    heavy(
        "render.cluster_lod",
        r#"{ "entities": [4294967301, 4294967302], "target_triangles": 2000, "dry_run": true }"#,
        &[
            "F0003",
            "cluster_lod_bad_mesh",
            "cluster_lod_deforming",
            "cluster_lod_no_mesh",
            "cluster_lod_screen_size",
        ],
        &[
            items("entities", 256),
            range("target_triangles", 1.0, 10_000_000.0),
            range("screen_size", 0.0, 1.0),
        ],
    ),
    // Cook diet report (row C-04, ADR-8461): F0016 when the profile's pak has no report, F0013 for
    // one that does not read.
    c(
        "assets.diet_report",
        r#"{ "profile": "release", "platform": "linux" }"#,
        &[
            "F0013",
            "F0016",
            "diet_report_bad_param",
            "diet_report_not_written",
            "diet_report_unreadable",
        ],
        &[],
    ),
    // The report outbox (ADR-8402, book/agents/report-outbox.md): no logs directory and no ledger.
    heavy("report.outbox_status", r#"{}"#, &["outbox_unavailable"], &[]),
    // Lockstep projectiles and the aim solver (ADR-8509). No range limits: the handler answers
    // `steps_limit` and `bad_params` with the field named.
    c(
        "detsim.projectile_simulate",
        r#"{ "launch": { "pos": [0.0, 1.0, 0.0], "vel": [20.0, 15.0, 0.0] }, "params": { "radius_m": 0.05, "restitution": 0.5, "max_bounces": 2 }, "geometry": { "ground_y": 0.0 }, "steps": 600, "sample_every": 10 }"#,
        &["bad_params", "steps_limit"],
        &[],
    ),
    c(
        "detsim.aim_solve",
        r#"{ "delta": [150.0, 5.0, 40.0], "speed": 80.0, "params": { "drag_per_m": 0.004 }, "drag": true, "iterations": 8 }"#,
        &["bad_params", "steps_limit"],
        &[],
    ),
    c(
        "input.keyboard_layout",
        r#"{ "layout": "colemak" }"#,
        &["keyboard_layout_bad_params"],
        &[bytes("layout", 32)],
    ),
    c(
        "input.keyboard_keymap",
        r#"{ "logical": "a" }"#,
        &["F0013", "keyboard_keymap_bad_params"],
        &[bytes("logical", 64), bytes("physical", 64)],
    ),
    // Leashed photo mode (ADR-8415, book/agents/photo-mode.md).
    c("photo.enter", r#"{}"#, &["photo_not_allowed"], &[]),
    c("photo.set", r#"{}"#, &[], &[]),
    c(
        "photo.capture",
        r#"{}"#,
        &[
            "path_outside_project",
            "photo_capture_io",
            "photo_inactive",
            "photo_no_directory",
            "photo_not_allowed",
        ],
        &[],
    ),
    c("photo.status", r#"{}"#, &[], &[]),
    // UI pointer claims (book/agents/ui-input.md, ADR-7976).
    c(
        "input.pointer_claims",
        r#"{ "watch": ["Fire"] }"#,
        &[
            "pointer_claims_bad_params",
            "pointer_claims_not_installed",
            "pointer_claims_not_watched",
            "pointer_claims_unknown_action",
        ],
        &[],
    ),
    // Overlay asset roots (book/agents/cook-overlay-roots.md, ADR-8155).
    c(
        "cook.overlay_roots",
        r#"{ "platform": "linux", "path": "tables/weapons.table.ron" }"#,
        &["overlay_path_invalid", "overlay_roots_config_invalid"],
        &[bytes("platform", 32), bytes("path", 1024)],
    ),
    // Grounded placement and the built-in install tiers (ADR-8036).
    c(
        "content.check_placement",
        r#"{ "objects": [{ "id": "marker", "x": 0, "z": 0 }], "half_extent": 100 }"#,
        &["placement_bad_input"],
        &[
            items("objects", 4096),
            range("objects", -10_000_000.0, 10_000_000.0),
            range("ground_y", -1_000_000.0, 1_000_000.0),
            range("half_extent", 0.0, 1_000_000_000.0),
            range("ground_tolerance_m", 0.0, 10_000.0),
            range("edge_tolerance_m", 0.0, 10_000.0),
            range("spawn_ring_m", 0.0, 10_000.0),
            range("spawn_rise_over_run", 0.0, 100.0),
        ],
    ),
    c(
        "content.install_tier",
        r#"{ "tier": "low" }"#,
        &["install_tier_unknown"],
        &[bytes("tier", 64)],
    ),
    // The lockstep hover (book/agents/det-hover.md). `steps` and `dt` are checked by the handler
    // (hover_steps_limit, hover_bad_input), not by a contract limit.
    heavy(
        "detsim.hover_step",
        r#"{ "input": { "throttle": 1.0, "steer": 0.25 }, "steps": 60 }"#,
        &["hover_bad_input", "hover_bad_params", "hover_steps_limit"],
        &[],
    ),
    heavy(
        "detsim.hover_probe",
        r#"{ "script": "accel" }"#,
        &["hover_bad_input", "hover_bad_params"],
        &[],
    ),
    c("detsim.hover_list", r#"{}"#, &[], &[]),
    c(
        "detsim.hover_get",
        r#"{ "entity": 4294967296 }"#,
        &["hover_no_hull"],
        &[],
    ),
    c(
        "detsim.hover_set_input",
        r#"{ "entity": 4294967296, "input": { "throttle": 1.0 } }"#,
        &["hover_bad_input", "hover_no_hull"],
        &[],
    ),
    // A `.hoverhull.ron` checked on the host (ADR-8512). Exactly one of `text` or `path`.
    c(
        "detsim.hover_hull_check",
        r#"{ "text": "(format_version: 1, name: \"scout\")" }"#,
        &[
            "bad_flight",
            "bad_name",
            "bad_version",
            "inverted_range",
            "negative",
            "not_finite",
            "out_of_range",
            "parse_error",
            "zero_rate",
        ],
        &[bytes("text", 1 << 20), bytes("path", 4096)],
    ),
    c(
        "rules.match_assign",
        r#"{ "group": [ { "unit": 1 }, { "unit": 2 } ] }"#,
        &[
            "match_rules_unavailable",
            "match_seat_bad",
            "match_seat_limit",
            "match_seat_missing",
            "match_stat_cap",
            "match_team_switch_refused",
        ],
        &[items("group", 64)],
    ),
    c("ai.debug_layers", "{}", &[], &[]),
    c(
        "ai.debug_layers_set",
        r#"{"layers":["bt","squad"],"filter":"radius","radius":12.5}"#,
        &["bad_filter", "unknown_layer"],
        &[],
    ),
    // Cooked world geometry (spec 121 § 12, ADR-8386, ADR-8398, ADR-8627). Error lists are sorted.
    c(
        "terrain.surface_at",
        r#"{ "points": [[12.0, 4.0, 1.0]], "tolerance_m": 0.0 }"#,
        &[
            "F0003",
            "bad_point",
            "layers_loading",
            "no_world_geom",
            "non_finite",
            "out_of_map",
            "too_many_points",
            "unknown_section",
        ],
        &[bytes("map", 256)],
    ),
    c(
        "terrain.segment",
        r#"{ "from": [12.0, 40.0, 4.0], "to": [12.0, -40.0, 4.0] }"#,
        &[
            "F0003",
            "bad_mask",
            "bad_point",
            "layers_loading",
            "no_world_geom",
            "non_finite",
            "out_of_map",
        ],
        &[bytes("map", 256)],
    ),
    c(
        "terrain.mesh_layers",
        r#"{}"#,
        // No geometry answers `loaded: false`, not `no_world_geom` (ADR-8576 item 6, ADR-8627).
        &["F0003", "layers_loading", "unknown_section"],
        &[bytes("map", 256)],
    ),
    c("terrain.shell_settings", r#"{}"#, &[], &[]),
    c(
        "terrain.set_shell_settings",
        r#"{ "draw_meshes": false }"#,
        &["shell_settings_invalid"],
        &[],
    ),
    c(
        "terrain.bake_report",
        r#"{ "map": "switchbacks" }"#,
        &["F0003", "layers_loading", "no_bake_report", "no_world_geom"],
        &[bytes("map", 256)],
    ),
    c(
        "terrain.blockers",
        r#"{ "set": 0, "active": true }"#,
        &[
            "F0003",
            "blocker_sim_owned",
            "blocker_unknown",
            "layers_loading",
            "no_world_geom",
            "unknown_section",
        ],
        &[bytes("map", 256)],
    ),
    // D1 ground edits on the loaded geometry state (spec 121 § 12, KI-WD-025, ADR-10491).
    c(
        "terrain.ground_edit",
        r#"{ "crater": { "x_mm": 0, "z_mm": 0, "radius_mm": 3000, "depth_mm": 450 } }"#,
        &[
            "F0003",
            "blocker_sim_owned",
            "edit_in_voxel_volume",
            "edit_out_of_map",
            "edit_out_of_range",
            "edit_too_large",
            "layers_loading",
            "no_world_geom",
        ],
        &[bytes("map", 256)],
    ),
    c(
        "terrain.ground_edits",
        r#"{}"#,
        &["F0003", "layers_loading", "no_world_geom"],
        &[bytes("map", 256)],
    ),
    // Lockstep ground vehicles (book/agents/det-ground-vehicles.md, ADR-8551). Refusals are F0002 with
    // data.reason bad_model, bad_params or steps_limit (the handler checks `steps` itself so that a count
    // past 10000 answers steps_limit).
    c(
        "detsim.ground_vehicle_simulate",
        r#"{ "model": "tracked", "steps": 60, "inputs": [ { "left_throttle": 1.0, "right_throttle": 0.5 } ] }"#,
        &[],
        &[items("inputs", 10_000)],
    ),
    c(
        "rules.spawn_preview",
        r#"{ "player": 4294967297 }"#,
        &["spawn_player_missing"],
        &[],
    ),
    // Rule sets as content (`.rules.ron` v1, ADR-8694). Error lists are sorted.
    c("rules.ruleset_list", r#"{}"#, &[], &[]),
    c(
        "rules.ruleset_get",
        r#"{ "id": "ctf", "options": {} }"#,
        &[
            "ruleset_cycle",
            "ruleset_depth",
            "ruleset_invalid",
            "ruleset_option_kind",
            "ruleset_option_range",
            "ruleset_option_unknown",
            "ruleset_unknown",
        ],
        &[bytes("id", 64)],
    ),
    c(
        "rules.ruleset_validate",
        r#"{ "text": "(format_version: 1, id: \"ctf_long\", extends: \"ctf\", session: (objectives: (capture_limit: 5)))" }"#,
        &[
            "ruleset_cycle",
            "ruleset_depth",
            "ruleset_duplicate",
            "ruleset_invalid",
            "ruleset_option_kind",
            "ruleset_option_range",
            "ruleset_option_unknown",
            "ruleset_parse",
            "ruleset_too_large",
            "ruleset_unknown",
            "ruleset_version",
        ],
        &[bytes("text", 256 * 1024)],
    ),
    c(
        "rules.match_report",
        r#"{ "tagged": [{ "team": 1, "tag": "capital", "count": 0 }], "holders": [{ "objective": 7, "team": 2 }] }"#,
        &["match_rules_unavailable", "match_victory_settings"],
        &[
            items("defeat", 256),
            items("holders", 256),
            items("scores", 256),
            items("tagged", 256),
        ],
    ),
    // Pack provenance records into `.meta` provenance (ADR-8834, book/agents/provenance-import.md).
    c(
        "assets.provenance_import",
        r#"{ "records": ["provenance"], "under": "packs/base", "dry_run": true }"#,
        &[
            "path_outside_project",
            "provenance_import_conflict",
            "provenance_import_invalid",
            "provenance_import_unreadable",
            "provenance_import_write_failed",
        ],
        &[items("records", 256)],
    ),
    // Client capture on a NetLink (book/agents/net-capture.md, ADR-8890). Refusals are F0002 with
    // data.reason.
    c(
        "net.capture_start",
        r#"{ "ring_bytes": 16777216 }"#,
        &["capture_config_invalid", "capture_no_client"],
        &[],
    ),
    c(
        "net.capture_save",
        r#"{ "path": "client.netcapture", "label": "lag report", "overwrite": false, "stop": false }"#,
        &[
            "capture_empty",
            "capture_exists",
            "capture_io",
            "capture_not_started",
            "path_outside_project",
        ],
        &[],
    ),
    c(
        "nav.check_stair",
        r#"{ "x": 0, "z": 0, "direction": "+x", "width_m": 2, "y0_m": 0, "rise_m": 2, "run_m": 0.6 }"#,
        &["nav_stair_input"],
        &[],
    ),
    c(
        "vfx.damage_decal_atlas",
        r#"{ "generate": false }"#,
        &["decal_atlas_input"],
        &[],
    ),
    // Decal footstep surfaces (ADR-8829): F0016 without a decal pool.
    c(
        "vfx.decal_surface_at",
        r#"{ "point": [0.0, 0.0, 0.0] }"#,
        &["F0016"],
        &[range("point", -1000000.0, 1000000.0)],
    ),
    c(
        "rules.match_results",
        r#"{ "since": "2026-11-18", "limit": 5 }"#,
        &["match_results_bad_since", "match_results_unavailable"],
        &[range("limit", 1.0, 200.0)],
    ),
    c(
        "rules.match_result",
        r#"{ "match_id": "6d617463-682d-7265-7375-6c7400000001" }"#,
        &[
            "match_result_bad_id",
            "match_result_malformed",
            "match_result_newer",
            "match_result_not_found",
            "match_result_read_failed",
            "match_result_too_large",
            "match_results_unavailable",
        ],
        &[],
    ),
    // Locomotion quality (ADR-8708, book/agents/locomotion-quality.md). The simulate handlers check
    // `steps` themselves so a count past 20000 answers simulate_too_long.
    c(
        "anim.locomotion_state",
        r#"{ "entity": 4294967310 }"#,
        &["no_locomotion", "no_such_entity"],
        &[],
    ),
    heavy(
        "anim.gait_simulate",
        r#"{ "steps": 600, "ground": { "kind": "rubble", "amplitude": 0.1, "seed": 7 }, "inputs": [[1.0, 0.0, 0.0, 300], [0.0, 0.0, 1.0]] }"#,
        &[
            "F0003",
            "bad_ground",
            "gait_floor",
            "gait_input",
            "gait_io",
            "gait_legs",
            "gait_parse",
            "gait_pattern",
            "gait_settings",
            "gait_state",
            "gait_step_too_large",
            "gait_version",
            "simulate_too_long",
        ],
        &[items("inputs", 20_000), bytes("gait_asset", 1024)],
    ),
    heavy(
        "anim.foot_plant_simulate",
        r#"{ "steps": 180, "speed_scale": 1.15, "ground": { "kind": "flat" } }"#,
        &["bad_ground", "simulate_too_long"],
        &[],
    ),
    c(
        "anim.ik_report",
        r#"{ "entity": 4294967310, "enable": true }"#,
        &["no_animator", "no_such_entity"],
        &[],
    ),
    // The game pause key and its screen (ADR-10104, book/agents/game-pause.md). F0002 data.reason codes.
    c(
        "game.pause",
        r#"{}"#,
        &[
            "F0018",
            "game_pause_not_installed",
            "game_pause_off",
            "networked_session",
        ],
        &[],
    ),
    c(
        "game.resume",
        r#"{}"#,
        &["F0018", "game_pause_not_installed"],
        &[],
    ),
    c("game.pause_state", r#"{}"#, &["game_pause_not_installed"], &[]),
    // Ray-traced reflections, part 1 (ADR-10115, book/agents/rt-reflections.md).
    c("render.get_rt_reflections", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_rt_reflections",
        r#"{ "on": true, "roughness_cutoff": 0.4, "half_res": true, "denoise": true }"#,
        &["F0003", "rt_invalid_cutoff"],
        &[range("roughness_cutoff", 0.0, 1.0)],
    ),
    // Monitors, video modes and exclusive fullscreen (ADR-10274, book/agents/display-modes.md).
    c(
        "display.list_monitors",
        r#"{ "refresh": true }"#,
        &["display_bad_params", "display_unavailable"],
        &[],
    ),
    c(
        "display.output_size",
        r#"{ "mode": "exclusive", "width": 1920, "height": 1080 }"#,
        &[
            "display_bad_params",
            "display_bad_refresh",
            "display_bad_size",
            "display_monitor_not_found",
            "display_unavailable",
        ],
        &[],
    ),
    c(
        "display.set_fullscreen",
        r#"{ "mode": "exclusive", "width": 1920, "height": 1080, "refresh_hz": 144, "dry_run": true }"#,
        &[
            "display_bad_params",
            "display_bad_refresh",
            "display_bad_size",
            "display_monitor_not_found",
            "display_unavailable",
        ],
        &[],
    ),
    // Match saves (ADR-10372, book/agents/match-saves.md). Container checks only.
    c(
        "match.save_info",
        r#"{ "path": "checkpoint.matchsave" }"#,
        &[
            "match_save_corrupt",
            "match_save_io",
            "match_save_newer_format",
            "match_save_too_large",
        ],
        &[],
    ),
    c(
        "match.verify",
        r#"{ "path": "checkpoint.matchsave" }"#,
        &[
            "match_save_corrupt",
            "match_save_io",
            "match_save_newer_format",
            "match_save_too_large",
        ],
        &[],
    ),
    // Lockstep match save and load (ADR-10403, book/agents/match-saves.md).
    c(
        "match.save",
        r#"{ "path": "checkpoint.matchsave", "tick": 40, "delay": 2, "world_hash": 1, "world_hex": "0102", "corroborated": false, "label": "checkpoint", "game_id": "g" }"#,
        &[
            "match_save_corrupt",
            "match_save_io",
            "match_save_not_started",
            "match_save_too_large",
        ],
        &[],
    ),
    c(
        "match.load",
        r#"{ "path": "checkpoint.matchsave" }"#,
        &[
            "match_save_corrupt",
            "match_save_io",
            "match_save_kind",
            "match_save_newer_format",
            "match_save_too_large",
        ],
        &[],
    ),
    c(
        "nav.bake",
        r#"{"scope":"level"}"#,
        &["bad_params", "bake_running", "no_level"],
        &[],
    ),
    c("nav.bake_status", r#"{}"#, &["bad_params"], &[]),
    c(
        "logs.retention_status",
        r#"{"root":"peer-logs"}"#,
        &["retention_io", "retention_root", "scan_incomplete"],
        &[bytes("root", 4096)],
    ),
    c(
        "logs.retention_inspect",
        r#"{"root":"peer-logs","session":"match-001"}"#,
        &[
            "retention_io",
            "retention_not_owned",
            "retention_root",
            "scan_incomplete",
        ],
        &[bytes("root", 4096), bytes("session", 128)],
    ),
    c(
        "logs.retention_prune_preview",
        r#"{"root":"peer-logs"}"#,
        &["retention_io", "retention_root", "scan_incomplete"],
        &[bytes("root", 4096)],
    ),
    c(
        "logs.retention_prune",
        r#"{"root":"peer-logs"}"#,
        &[
            "retention_io",
            "retention_refused",
            "retention_root",
            "scan_incomplete",
        ],
        &[bytes("root", 4096)],
    ),
    // Injected-input stamp in display intervals (ADR-10506, book/agents/input-latency.md).
    c(
        "play.input_latency",
        r#"{"fifo_interval":8,"samples":[{"id":1,"sample_at":0},{"id":2,"sample_at":16}],"frames":[{"frame":1,"read":[],"present_return_at":8},{"frame":2,"read":[1],"present_return_at":16},{"frame":3,"read":[2],"present_return_at":40}]}"#,
        &[
            "input_latency_clock",
            "input_latency_duplicate",
            "input_latency_empty",
            "input_latency_fifo",
            "input_latency_params",
            "input_latency_too_many",
            "input_latency_unread",
        ],
        &[],
    ),
    // User disk-cache cap (ADR-8011). `{}` reports; enforce and cap_gib change disk state.
    c(
        "platform.cache_cap",
        r#"{}"#,
        &["cache_cap_bad_params", "cache_cap_io"],
        &[],
    ),
    // Projectile penetration and ricochet, hover hull contact (ADR-10747,
    // book/agents/det-penetration-hull-contact.md). The handlers answer the limits themselves.
    c(
        "detsim.projectile_penetrate",
        r#"{ "launch": { "vel": [300.0, 0.0, 0.0] }, "params": { "gravity_scale": 0.0 }, "rules": { "penetration_m": 0.02, "ref_speed_m_s": 300.0, "ricochet_angle_deg": 20.0 }, "geometry": { "boxes": [ { "min": [10.0, -5.0, -5.0], "max": [10.01, 5.0, 5.0], "armor": { "thickness_m": 0.01 } } ] }, "steps": 60 }"#,
        &["bad_params", "steps_limit"],
        &[],
    ),
    c(
        "detsim.hover_fleet_collide",
        r#"{ "hulls": [ { "pos": [-30.0, 0.0], "yaw": 1.5707964, "input": [1.0, 0.0, 0.0] }, { "pos": [0.0, -30.0], "input": [1.0, 0.0, 0.0] } ], "steps": 600 }"#,
        &["hover_bad_input", "hover_bad_params", "hover_steps_limit"],
        &[],
    ),
    // The deterministic articulated mount (ADR-14257, book/agents/phys-mount.md).
    c(
        "detsim.mount_step",
        r#"{ "settings": { "yaw": { "max_rate": 1.5 }, "pitch": { "limit": { "min": -0.2, "max": 1.0 } }, "stabilization": "world" }, "parent": { "angular_velocity": [0.0, 0.5, 0.0] }, "aim": { "point": [20.0, 5.0, -40.0] }, "steps": 120 }"#,
        &["mount_bad_params", "mount_steps_limit"],
        &[],
    ),
    // Opt-in log sharing (ADR-10631). The examples write nothing: `dry_run`, and a send preview.
    c("logs.sharing_status", r#"{}"#, &["logs_no_config_dir"], &[]),
    c(
        "logs.sharing_set",
        r#"{"enabled":true,"user_answered":true,"dry_run":true}"#,
        &[
            "logs_bad_params",
            "logs_bad_tester",
            "logs_io",
            "logs_needs_user_answer",
            "logs_no_config_dir",
            "logs_unsupported_platform",
        ],
        &[bytes("tester", 40)],
    ),
    heavy(
        "logs.send",
        r#"{"summary":"the editor froze while saving"}"#,
        &["logs_io", "logs_no_config_dir", "logs_unsupported_platform"],
        &[bytes("summary", 4096)],
    ),
    // The frame's linear HDR colour, NaN and infinity count (ADR-10908): one extra frame.
    heavy(
        "seeing.hdr_check",
        r#"{ "width": 640, "height": 360 }"#,
        &[
            "hdr_check_no_device",
            "hdr_check_no_frame",
            "hdr_check_no_hdr_target",
            "hdr_check_render_failed",
        ],
        &[range("width", 16.0, 4096.0), range("height", 16.0, 4096.0)],
    ),
    // A plant's dynamics model (spec 141 § 12, ADR-10974, book/agents/foliage-dynamics.md).
    c(
        "foliage.plant",
        r#"{ "asset": "plants/oak.plantdyn.bin" }"#,
        &[
            "F0003",
            "foliage_not_a_plant",
            "foliage_rig_too_large",
            "foliage_unknown_preset",
            "plantdyn_invalid",
            "plantdyn_parse",
            "plantdyn_version",
        ],
        &[bytes("asset", 4096)],
    ),
    c("safe_area.get", r#"{}"#, &[], &[]),
    c("safe_area.set_override", r#"{ "clear": true }"#, &[], &[]),
    // Crowd promotion (book/agents/crowd-promotion.md, ADR-10992).
    c(
        "crowd.promote",
        r#"{ "agent": 12 }"#,
        &[
            "bad_agent",
            "crowd_already_promoted",
            "crowd_cap_reached",
            "crowd_client_side",
            "crowd_not_agent",
            "crowd_not_running",
        ],
        &[range("agent", 0.0, 4294967295.0)],
    ),
    c(
        "crowd.demote",
        r#"{ "entity": 4294967310 }"#,
        &["bad_entity", "crowd_client_side", "crowd_not_promoted"],
        &[],
    ),
    c("crowd.promotion_status", r#"{}"#, &["crowd_not_running"], &[]),
    // Crowd files (book/agents/crowd-files.md, ADR-16641).
    c(
        "crowd.validate",
        r#"{ "path": "assets/crowds/rifleman.crowdbrain.ron" }"#,
        &["F0003"],
        &[bytes("text", 8388608)],
    ),
    // The wind field (ADR-11450, book/agents/wind-field.md). The handlers check their ranges.
    c("wind.field", r#"{}"#, &["F0003"], &[]),
    c(
        "wind.sample",
        r#"{ "points": [[0.0, 10.0, 0.0], [25.0, 2.0, -5.0]] }"#,
        &["F0003"],
        &[items("points", 4096)],
    ),
    c(
        "wind.set_field",
        r#"{ "turbulence": 0.2, "gustiness": 0.3, "seed": 7 }"#,
        &[],
        &[],
    ),
    c(
        "wind.gust",
        r#"{ "amplitude": 4.0, "direction": [1.0, 0.0], "extent": 200.0 }"#,
        &["F0003", "wind_gust_limit"],
        &[],
    ),
    c(
        "wind.add_source",
        r#"{ "kind": "radial", "position": [0.0, 2.0, 0.0], "strength_m_per_s": 6.0, "radius_m": 8.0 }"#,
        &["F0003", "wind_source_limit"],
        &[],
    ),
    c("wind.remove_source", r#"{ "id": 4294967310 }"#, &["F0003"], &[]),
    // Shadow filter mode and stochastic PCSS (book/agents/stochastic-soft-shadows.md, ADR-10976):
    // F0003 without RenderSettings; F0002 with data.reason (shadow_filter_mode_unknown,
    // shadow_filter_mode_unavailable, shadow_taps_out_of_range, shadow_taps_need_mode_5). The
    // handler answers the ranges itself, so each keeps its own reason.
    c("render.get_shadow_filter", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_shadow_filter",
        r#"{ "mode": 5, "sun_taps": 8, "local_taps": 8 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "anim.notify_map_get",
        r#"{}"#,
        &["notify_map_invalid", "notify_map_io", "notify_map_missing"],
        &[],
    ),
    c(
        "anim.notify_map_edit",
        r#"{"asset":"anim/walk.notifymap.ron","edit":{"op":"load"}}"#,
        &[
            "notify_map_invalid",
            "notify_map_io",
            "notify_map_missing",
            "notify_map_no_undo",
        ],
        &[],
    ),
    c(
        "anim.notify_log",
        r#"{"frames":60}"#,
        &["notify_map_invalid"],
        &[range("frames", 0.0, 120.0)],
    ),
    c("render.looks", r#"{ "entity": 4294967301 }"#, &["F0003"], &[]),
    c(
        "render.set_looks",
        r#"{ "entity": 4294967301, "sort_bias": -1 }"#,
        &["F0003"],
        &[],
    ),
    // Platform robustness (ADR-11031).
    c("diagnostics.alloc_failures", r#"{}"#, &[], &[]),
    c(
        "platform.inheritable_handles",
        r#"{}"#,
        &["inheritable_handles_unavailable"],
        &[],
    ),
    c("render.device_recovery", r#"{}"#, &[], &[]),
    c(
        "render.set_device_recovery",
        r#"{ "max_attempts": 1 }"#,
        &["device_recovery_bad_param"],
        &[range("max_attempts", 0.0, 16.0)],
    ),
    c(
        "audio.voice_budget",
        r#"{}"#,
        &[
            "F0013",
            "audio_sound_not_found",
            "audio_voice_not_found",
            "audio_voice_start_failed",
        ],
        &[range("priority", -1000000.0, 1000000.0)],
    ),
    c("stage.current", r#"{}"#, &[], &[]),
    c(
        "stage.request",
        r#"{ "stage": "match" }"#,
        &["stage_driver_absent", "stage_name_invalid"],
        &[range("loading_frames", 0.0, 600.0)],
    ),
    c(
        "material.graph_fallback",
        r#"{ "entity": 4294967301 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "material.set_graph_fallback",
        r#"{ "entity": 4294967301, "policy": "skip" }"#,
        &["F0003"],
        &[],
    ),
    c("ui.last_click", "{}", &[], &[]),
    c(
        "ui.layout_invalidations",
        r#"{ "record": true, "frames": 10 }"#,
        &[],
        &[],
    ),
    c("render.volumes", r#"{}"#, &[], &[]),
    c(
        "render.set_volume_quality",
        r#"{ "steps": 256, "shadow_res": 16 }"#,
        &[],
        &[range("steps", 1.0, 8192.0), range("shadow_res", 1.0, 64.0)],
    ),
    heavy(
        "scene.volume_from_fluid",
        r#"{ "fluid_entity": 1, "frame": 0 }"#,
        &[],
        &[
            range("fluid_entity", 1.0, 4294967295.0),
            range("frame", 0.0, 99999.0),
        ],
    ),
    heavy(
        "audio.offline_tools",
        r#"{ "operation": "levels", "samples": [0, 0.5, -1], "channels": 1 }"#,
        &["F0003"],
        &[items("samples", 65536)],
    ),
    heavy(
        "terrain.offline_tools",
        r#"{ "operation":"diff", "frame":{"cols":2,"rows":2,"cell_m":[1,1],"origin":[0,0]}, "heights":[0,0,0,0], "after":[0,1,0,0] }"#,
        &["op_bad_grid", "op_bad_param", "op_non_finite"],
        &[items("heights", 65536), items("after", 65536)],
    ),
    c(
        "play.physical_plan",
        r#"{ "executable":"build/player", "track":"tests/menu.track.ron", "out":"build/play-proof" }"#,
        &["F0003"],
        &[range("max_millis", 1.0, 3600000.0), items("walkto", 2)],
    ),
    c("diagnostics.lifeline", r#"{}"#, &[], &[]),
    // The foliage dynamics run time (ADR-10994, book/agents/foliage-dynamics.md).
    c("foliage.dynamics", r#"{}"#, &["F0003"], &[]),
    c(
        "foliage.set_dynamics",
        r#"{ "tier": "steam_deck", "budgets": { "t1_plants": 4096 } }"#,
        &["foliage_unknown_tier"],
        &[],
    ),
    // The auto-rig and the adopt migrator (spec 141 § 9.1, § 11.2, ADR-10995).
    heavy(
        "foliage.auto_rig",
        r#"{ "mesh": "plants/shrub.glb", "bone_budget": 64 }"#,
        &[
            "F0003",
            "foliage_no_rig",
            "foliage_not_a_plant",
            "plantdyn_cook_input",
        ],
        &[bytes("mesh", 4096), range("bone_budget", 1.0, 256.0)],
    ),
    heavy(
        "foliage.adopt",
        r#"{ "mesh": "plants/shrub.glb", "entity": 4294967297 }"#,
        &[
            "F0003",
            "foliage_no_rig",
            "foliage_not_a_plant",
            "foliage_unknown_preset",
            "plantdyn_cook_eigen",
            "plantdyn_cook_input",
            "plantdyn_cook_meshlets",
            "plantdyn_cook_write",
        ],
        &[
            bytes("mesh", 4096),
            bytes("out_dir", 4096),
            bytes("preset", 64),
            range("bone_budget", 1.0, 256.0),
        ],
    ),
    // Contact with plants (spec 141 § 6, ADR-11019).
    c("foliage.contacts", r#"{ "debug": true }"#, &["F0003"], &[]),
    c(
        "foliage.push",
        r#"{ "position": [0.0, 1.0, 0.0], "radius": 0.3, "velocity": [1.5, 0.0, 0.0], "ticks": 90 }"#,
        &["F0003", "foliage_push_limit"],
        &[
            range("radius", 0.01, 10.0),
            range("half_height", 0.0, 10.0),
            range("mass", 0.01, 1.0e6),
            range("ticks", 1.0, 3600.0),
            range("strength", 0.0, 10.0),
        ],
    ),
    // The grass trample field (spec 141 § 6.4, § 7.2, ADR-11174).
    c(
        "foliage.trample",
        r#"{ "center": [0.0, 0.0], "radius": 2.0 }"#,
        &["F0003"],
        &[
            range("radius", 0.0, 64.0),
            range("step", 0.01, 64.0),
            range("limit", 1.0, 16384.0),
        ],
    ),
    c("foliage.clear_trample", "{}", &["F0003"], &[]),
    c(
        "foliage.break",
        r#"{ "entity": 4294967297, "bone": 3 }"#,
        &["F0003", "foliage_not_a_plant", "foliage_unknown_bone"],
        &[],
    ),
    // Conversations over the network (ADR-3243).
    c(
        "net.conversation_state",
        r#"{ "history": 8 }"#,
        &["F0003", "net_conversation_not_installed"],
        &[range("history", 0.0, 256.0)],
    ),
    // The pipeline manifest recorder (ADR-14654).
    c("render.pipeline_manifest", "{}", &[], &[]),
    c(
        "render.pipeline_manifest_record",
        r#"{ "path": "manifests/opening.rpman", "tags": ["main_menu"] }"#,
        &["F0011"],
        &[items("tags", 64), bytes("path", 4096)],
    ),
    c(
        "render.pipeline_manifest_stop",
        r#"{ "entries": true }"#,
        &[],
        &[],
    ),
    // Planar reflection views (ADR-14607, ADR-15274).
    c("render.planar_reflections", "{}", &[], &[]),
    c(
        "render.planar_reflector_add",
        r#"{ "origin": [0, 0, 0], "normal": [0, 1, 0], "half_extents": [4, 0.05, 4], "resolution_scale": 0.5, "max_distance": 80, "clip_plane_bias": 0.02, "reduced_quality": false, "roughness_blur": 0, "name": "Pond" }"#,
        &["planar_reflector_bad_params"],
        &[
            range("resolution_scale", 0.0625, 1.0),
            range("max_distance", 0.0, 10_000_000.0),
            range("clip_plane_bias", 0.0, 100.0),
            range("roughness_blur", 0.0, 64.0),
        ],
    ),
    c("render.planar_reflectors", "{}", &[], &[]),
    c(
        "render.planar_reflection_debug",
        r#"{ "mode": "texture" }"#,
        &["planar_reflection_debug_bad_mode"],
        &[],
    ),
    // Pipeline manifest replay (ADR-14836): draws every recorded frame on the warm helpers.
    heavy(
        "render.pipeline_manifest_replay",
        r#"{ "path": "manifests/opening.rpman" }"#,
        &["F0011"],
        &[bytes("path", 4096)],
    ),
    // Focus-loss audio policy (book/agents/audio-focus.md).
    c("audio.state", r#"{}"#, &["F0013"], &[]),
    c(
        "audio.set_focus_policy",
        r#"{ "policy": "duck", "db": -12.0 }"#,
        &["F0013", "audio_focus_policy_bad_params"],
        &[range("db", -100.0, 0.0)],
    ),
    c("destruction.box_cut_stats", r#"{}"#, &["F0003"], &[]),
    heavy(
        "material.tint_preview",
        r#"{ "entity": 4294967301, "base_color": [0.5, 1.0, 0.0, 0.75], "emissive": [1.0, 0.0, 0.5], "emissive_intensity": 2.0 }"#,
        &["F0003"],
        &[items("base_color", 4), items("emissive", 3)],
    ),
    c(
        "render.shared_value_get",
        "{}",
        &["shared_value_unknown_entry", "shared_value_unknown_set"],
        &[],
    ),
    c(
        "render.shared_value_set",
        r#"{ "set": "weather", "entry": "tint", "value": [0.0, 1.0, 0.0] }"#,
        &[
            "shared_value_non_finite",
            "shared_value_type_mismatch",
            "shared_value_unknown_entry",
            "shared_value_unknown_set",
        ],
        &[],
    ),
    c(
        "render.shared_value_reset",
        r#"{ "set": "weather" }"#,
        &["shared_value_unknown_set"],
        &[],
    ),
    // Synthetic heightfield bake report (ADR-15252). Not terrain.bake_report.
    heavy(
        "terrain.build_report",
        r#"{ "resolution": 8, "steps": ["mountains", "droplet", "thermal"], "seed": 1, "platform": "desktop" }"#,
        &["limit_exceeded", "unknown_step"],
        &[
            range("resolution", 2.0, 65_535.0),
            items("steps", 8),
            range("droplets", 0.0, 64.0),
            range("max_steps", 0.0, 128.0),
            range("thermal_iterations", 0.0, 4.0),
        ],
    ),
    c(
        "terrain.estimate",
        r#"{ "resolution": 8, "steps": ["mountains"], "platform": "android" }"#,
        &["unknown_step"],
        &[
            range("resolution", 2.0, 65_535.0),
            items("steps", 8),
            range("droplets", 0.0, 64.0),
            range("max_steps", 0.0, 128.0),
            range("thermal_iterations", 0.0, 4.0),
        ],
    ),
    // GPU mesh maps (ADR-15356). The example is one triangle, so a seeded call finishes on the caller.
    heavy(
        "mesh.bake_maps",
        r#"{"low":{"positions":[[0,0,0],[1,0,0],[0,1,0]],"uvs":[[0,0],[1,0],[0,1]],"indices":[0,1,2]},"high":{"positions":[[0,0,0.1],[1,0,0.1],[0,1,0.1]],"indices":[0,1,2]},"maps":["normal"],"resolution":8,"padding":0,"wait":true,"device":"cpu"}"#,
        &[
            "mesh_bake_bad_params",
            "mesh_bake_cancelled",
            "mesh_bake_failed",
            "mesh_bake_gpu",
            "mesh_bake_io",
            "mesh_bake_no_device",
            "mesh_bake_no_pipeline",
            "mesh_bake_running",
            "mesh_bake_too_large",
        ],
        &[
            items("maps", 16),
            range("resolution", 1.0, 4096.0),
            range("front", 0.0, 1.0e6),
            range("rear", 0.0, 1.0e6),
            range("max_ray_distance", -1.0e6, 1.0e6),
            range("padding", 0.0, 512.0),
            range("ao_rays", 0.0, 4096.0),
            range("ao_distance", 0.0, 1.0e6),
            range("curvature_radius", 0.0, 1.0e6),
            range("thickness_distance", 0.0, 1.0e6),
            items("world_from_object", 16),
            bytes("low_path", 4096),
            bytes("high_path", 4096),
            bytes("out_dir", 4096),
            bytes("mesh_path", 4096),
            bytes("cage_path", 4096),
            items("height_range", 2),
            bytes("low_suffix", 64),
            bytes("high_suffix", 64),
        ],
    ),
    heavy(
        "mesh.bake_batch",
        r#"{"manifest":{"format":"meshbakebatch","version":1,"out_dir":"baked","defaults":{"maps":["normal"],"resolution":8},"items":[{"name":"crate","low_path":"crate_low.obj","high_path":"crate_high.obj"}]},"wait":true}"#,
        &[
            "mesh_bake_bad_params",
            "mesh_bake_cancelled",
            "mesh_bake_failed",
            "mesh_bake_io",
            "mesh_bake_no_pipeline",
            "mesh_bake_running",
        ],
        &[bytes("manifest_path", 4096), bytes("report_path", 4096)],
    ),
    c(
        "mesh.bake_status",
        "{}",
        &[
            "mesh_bake_bad_params",
            "mesh_bake_io",
            "mesh_bake_no_job",
            "mesh_bake_no_pipeline",
        ],
        &[
            bytes("link", 4096),
            bytes("high_hash", 32),
            bytes("high_path", 4096),
        ],
    ),
    c(
        "mesh.bake_cancel",
        "{}",
        &["mesh_bake_bad_params", "mesh_bake_no_job"],
        &[],
    ),
    c(
        "physics.debris_replay",
        r#"{"origin":[0,1,0],"velocity":[0,-2,0],"gravity":[0,0,0],"age":1,"tick_hz":1,"floor_point":[0,0,0],"floor_normal":[0,1,0],"restitution":0,"rest_speed":1,"max_ticks":10,"max_impacts":4,"normal_tolerance":0.001}"#,
        &[
            "debris_collision_budget",
            "debris_invalid_input",
            "debris_overflow",
            "debris_tick_budget",
            "debris_unsupported_sweep",
        ],
        &[],
    ),
    c(
        "physics.capture_probe",
        r#"{ "steps": 60, "channels": ["bodies", "contacts"] }"#,
        &["capture_probe_bad_input"],
        &[range("steps", 1.0, 600.0)],
    ),
    // Deterministic debris (book/agents/det-debris.md, ADR-14320).
    c(
        "physics.det_debris_step",
        r#"{ "reset": true, "mode": "strict", "quantize": false, "steps": 1 }"#,
        &["det_debris_bad_input"],
        &[],
    ),
    c("physics.det_debris_state", r#"{}"#, &[], &[]),
    // Client-side prediction with rewind (book/agents/physics-prediction.md, ADR-14720).
    c("physics.prediction_stats", r#"{}"#, &[], &[]),
    c(
        "physics.prediction_inject",
        r#"{ "entity": 4294967297, "ticks_ago": 4, "position_offset": [0.5, 0.0, 0.0] }"#,
        &[
            "prediction_bad_input",
            "prediction_dev_only",
            "prediction_off",
            "prediction_refused",
        ],
        &[],
    ),
    c(
        "physics.prediction_tiered",
        r#"{ "enabled": true, "near_radius_m": 30.0, "mid_radius_m": 100.0 }"#,
        &["prediction_bad_input", "prediction_off", "prediction_refused"],
        &[],
    ),
    // Physics v2 ragdolls (book/agents/ragdoll-v2.md, ADR-14307).
    c(
        "ragdoll.spawn_from_skeleton",
        r#"{ "position": [0.0, 2.0, 0.0], "stabilize": true }"#,
        &[
            "ragdoll_v2_bad_asset",
            "ragdoll_v2_bad_position",
            "ragdoll_v2_bad_skeleton",
            "ragdoll_v2_spawn_failed",
        ],
        &[items("position", 3), bytes("asset_ron", 262_144)],
    ),
    c(
        "ragdoll.set_strength",
        r#"{ "id": 1, "strength": 0.75, "mode": "powered", "steps": 10 }"#,
        &[
            "F0003",
            "ragdoll_v2_bad_mode",
            "ragdoll_v2_bad_solver",
            "ragdoll_v2_bad_steps",
            "ragdoll_v2_bad_strength",
            "ragdoll_v2_not_found",
            "ragdoll_v2_unknown_bone",
        ],
        &[range("steps", 0.0, 600.0)],
    ),
    c(
        "ragdoll.part_poses",
        r#"{ "id": 1 }"#,
        &["F0003", "ragdoll_v2_bad_solver", "ragdoll_v2_not_found"],
        &[],
    ),
    heavy(
        "physics.v2_vehicle_simulate",
        r#"{ "kind": "wheeled", "maneuver": "launch", "steps": 60 }"#,
        &[],
        &[items("inputs", 3_600)],
    ),
    c(
        "editor.brush_stroke_state",
        "{}",
        &[
            "brush_stroke_bad_value",
            "brush_stroke_unknown",
            "editor_not_running",
        ],
        &[],
    ),
    c(
        "editor.brush_stroke_set",
        r#"{ "brush": "mesh_paint", "stabilizer": 0.5 }"#,
        &[
            "brush_stroke_bad_value",
            "brush_stroke_unknown",
            "editor_not_running",
        ],
        &[],
    ),
    heavy(
        "editor.brush_stroke",
        r#"{ "brush": "terrain", "points": [[0, 0, 0], [1, 0, 0]] }"#,
        &[
            "brush_stroke_bad_value",
            "brush_stroke_no_target",
            "brush_stroke_unknown",
            "editor_not_running",
        ],
        &[items("points", 4096), items("pressures", 4096)],
    ),
    // Hover hulls as phys_core seam controllers with real per-part convex hulls (ADR-15574,
    // book/agents/hover-hull-seam.md).
    c(
        "detsim.hover_hull_seam",
        r#"{ "hull_types": [{ "half_length": 2.0, "half_width": 2.0, "mass_kg": 2000.0, "shape": { "parts": [{ "name": "chassis", "center": [0.0, -0.15, 0.0], "half": [2.0, 0.35, 2.0] }, { "name": "turret", "center": [0.0, 1.2, 0.0], "half": [0.4, 1.0, 0.5] }] } }], "hulls": [{ "pos": [0.0, -4.0], "input": [1.0, 0.0, 0.0] }], "bodies": [{ "entity_id": 100, "body_type": "dynamic", "pos": [0.0, 2.4, 1.0], "mass_kg": 60.0, "shape": { "sphere": { "radius": 0.2 } } }], "steps": 60 }"#,
        &["hover_bad_input", "hover_bad_params", "hover_steps_limit"],
        &[],
    ),
    // Spec hover (book/agents/det-hover-spec.md, ADR-15575). `steps` and `dt` are checked by the
    // handler (hover_spec_steps_limit, hover_spec_bad_input), not by a contract limit.
    heavy(
        "detsim.hover_spec_step",
        r#"{ "input": { "throttle": 1.0 }, "steps": 4 }"#,
        &[
            "hover_spec_bad_input",
            "hover_spec_bad_params",
            "hover_spec_steps_limit",
        ],
        &[],
    ),
    // Deterministic vehicle seats, APC boarding/unloading and pilot ejection (ADR-15582, book/agents/phys-seats.md).
    c(
        "detsim.seats_step",
        r#"{ "config": { "passenger_count": 2 }, "script": [ { "at_tick": 0, "action": "board", "occupant": 1 }, { "at_tick": 5, "action": "eject", "occupant": 1 } ], "steps": 120 }"#,
        &["seats_bad_params", "seats_steps_limit"],
        &[items("script", 256)],
    ),
    heavy(
        "physics.wreck_simulate",
        r#"{ "steps": 90, "pickup_tick": 40, "collector": [6,9,0], "radius_m": 10 }"#,
        &[],
        &[
            range("steps", 0.0, 600.0),
            items("collector", 3),
            range("restitution", 0.0, 1.0),
        ],
    ),
    c(
        "detsim.hover_fleet_disc_collide",
        r#"{ "preset": "compat", "hull_types": [ { "radius_m": 2.5, "mass_kg": 30000.0 } ], "hulls": [ { "id": 10, "pos": [-15.0, 0.0], "yaw": 1.5707964, "input": [1.0, 0.0, 0.0] }, { "id": 20, "pos": [0.0, -15.0], "input": [1.0, 0.0, 0.0] } ], "steps": 120 }"#,
        &["hover_bad_input", "hover_bad_params", "hover_steps_limit"],
        &[],
    ),
    c(
        "physics.hull_model_import",
        r#"{ "parts": [{ "name": "box", "points": [[-1,-1,-1],[1,-1,-1],[-1,1,-1],[1,1,-1],[-1,-1,1],[1,-1,1],[-1,1,1],[1,1,1]] }] }"#,
        &[
            "hull_model_bad_bytes",
            "hull_model_bad_magic",
            "hull_model_empty",
            "hull_sat_bad_params",
        ],
        &[
            bytes("bytes_hex", 2 * 1024 * 1024),
            bytes("magic_hex", 16),
            items("parts", 128),
        ],
    ),
    heavy(
        "physics.hull_sat_step",
        r#"{ "preset": "hover_legacy", "bodies": [{ "id": 1, "position": [0, 1, 0], "shape": { "kind": "sphere", "radius": 1.5 } }], "steps": 1 }"#,
        &[
            "hull_model_bad_bytes",
            "hull_model_bad_magic",
            "hull_model_empty",
            "hull_sat_bad_params",
            "hull_sat_steps_limit",
        ],
        &[items("bodies", 128), items("ground_impacts", 128)],
    ),
    heavy(
        "physics.v2_walker_gait_simulate",
        r#"{ "scenario": "flat_walk", "steps": 60 }"#,
        &[],
        &[items("inputs", 3_600)],
    ),
    // Framework hover contacts on HoverSeam (ADR-15613, book/agents/det-hover-contacts.md).
    c(
        "detsim.hover_contact_inspect",
        r#"{}"#,
        &["hover_bad_input", "hover_bad_params", "hover_steps_limit"],
        &[],
    ),
    c(
        "detsim.hover_contact_step",
        r#"{ "hulls": [{ "pos": [0.0, 0.0], "input": [1.0, 0.0, 0.0] }, { "pos": [0.0, 6.0] }], "obstacles": [{ "id": 1, "centre": [0.0, 1.0, 12.0], "half": [4.0, 2.0, 0.5] }], "steps": 1, "dt": 0.016666668, "floor_y": 0.0, "mode": "strict" }"#,
        &["hover_bad_input", "hover_bad_params", "hover_steps_limit"],
        &[],
    ),
    c(
        "detsim.hover_contact_assert",
        r#"{ "hulls": [{ "pos": [0.0, 0.0], "input": [1.0, 0.0, 0.0] }], "steps": 1, "mode": "strict", "expect": { "max_events": 10 } }"#,
        &[
            "hover_bad_input",
            "hover_bad_params",
            "hover_contact_assert",
            "hover_steps_limit",
        ],
        &[],
    ),
    // Swept-sphere hits against convex hull parts (ADR-15628, book/agents/projectile-hulls.md).
    c(
        "detsim.projectile_hull_cast",
        r#"{ "from": [0.0, 0.0, 5.0], "to": [0.0, 0.0, -5.0], "radius": 0.05, "hulls": [{ "body": 1, "parts": [{ "center": [0.0, 0.0, 0.0], "half": [1.0, 1.0, 1.0] }] }] }"#,
        &["projectile_hull_bad_input", "projectile_hull_limit"],
        &[],
    ),
    // Layered trimesh, ceiling, moving-body and tagged hover (ADR-15612, book/agents/hover-layered.md).
    c(
        "detsim.hover_layered",
        r#"{ "kind": "ramp", "steps": 30, "mode": "strict" }"#,
        &["hover_bad_input", "hover_bad_params", "hover_steps_limit"],
        &[range("steps", 1.0, 240.0)],
    ),
    c("physics.presentation_state", "{}", &[], &[]),
    heavy(
        "physics.presentation_preview",
        r#"{ "position": [0,3,0], "impulse": [1,0,0], "steps": 1 }"#,
        &["presentation_preview_invalid"],
        &[
            items("position", 3),
            items("impulse", 3),
            range("steps", 0.0, 120.0),
        ],
    ),
    // Rigid grapple and carried cargo on a hover seam (ADR-15625, book/agents/hover-tow-carry.md).
    c(
        "detsim.hover_tow_attach",
        r#"{ "hulls": [{ "pos": [0, 0], "mass_kg": 1000 }, { "pos": [0, -6], "mass_kg": 500 }], "tow": { "tug": 0, "target": 1, "mass_limit_kg": 2000, "offset": [0, 0, -4] }, "steps": 2 }"#,
        &[
            "tow_already_linked",
            "tow_bad_input",
            "tow_bad_params",
            "tow_dead_hull",
            "tow_mass_gate",
            "tow_not_linked",
            "tow_same_hull",
            "tow_steps_limit",
            "tow_unknown_slot",
        ],
        &[],
    ),
    c(
        "detsim.hover_tow_detach",
        r#"{ "hulls": [{ "pos": [0, 0], "mass_kg": 1000 }, { "pos": [0, -6], "mass_kg": 500 }], "tow": { "tug": 0, "target": 1, "mass_limit_kg": 2000, "offset": [0, 0, -4] }, "hold_steps": 0, "release_steps": 0, "detach_what": "tow" }"#,
        &[
            "tow_already_linked",
            "tow_bad_input",
            "tow_bad_params",
            "tow_dead_hull",
            "tow_mass_gate",
            "tow_not_linked",
            "tow_same_hull",
            "tow_steps_limit",
            "tow_unknown_slot",
        ],
        &[],
    ),
    c(
        "detsim.hover_tow_state",
        r#"{ "hulls": [{ "pos": [0, 0], "mass_kg": 1000 }], "steps": 1 }"#,
        &[
            "tow_already_linked",
            "tow_bad_input",
            "tow_bad_params",
            "tow_dead_hull",
            "tow_mass_gate",
            "tow_not_linked",
            "tow_same_hull",
            "tow_steps_limit",
            "tow_unknown_slot",
        ],
        &[],
    ),
    c(
        "material.silhouette_pom",
        r#"{ "entity": 4294967301 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "material.set_silhouette_pom",
        r#"{ "entity": 4294967301, "scale": 0.04, "min_steps": 8, "max_steps": 16, "fade_start": 12, "fade_end": 24, "opt_in": true, "clip_mask": true, "compute_curvature": true }"#,
        &["F0003"],
        &[],
    ),
    // Mechanical joints: gear, rack-and-pinion, pulley, Hermite path (book/agents/physics-joints.md, ADR-16716).
    c(
        "physics.joints",
        r#"{}"#,
        &["F0003", "joint_invalid_params", "joint_missing_entity"],
        &[],
    ),
    c(
        "physics.joint_create",
        r#"{ "entity": 1, "connected": 2, "kind": "gear", "params": { "ratio": 2.0 } }"#,
        &[
            "F0003",
            "joint_invalid_params",
            "joint_missing_entity",
            "joint_same_body",
        ],
        &[],
    ),
    c(
        "physics.joint_path_sample",
        r#"{ "entity": 1, "fraction": 0.5 }"#,
        &[
            "F0003",
            "joint_invalid_params",
            "joint_missing_entity",
            "joint_not_path",
        ],
        &[],
    ),
    c(
        "physics.joint_set_motor",
        r#"{ "entity": 1, "motor_mode": "velocity", "motor_target": 2.0 }"#,
        &[
            "F0003",
            "joint_invalid_params",
            "joint_missing_entity",
            "joint_no_motor",
        ],
        &[],
    ),
    // Contact queries and report-only contacts (ADR-16082, book/agents/physics-contact-queries.md).
    c(
        "physics.overlap_contacts",
        r#"{ "shape": { "kind": "sphere", "radius": 0.5 }, "position": [0, 0.4, 0] }"#,
        &[
            "F0003",
            "contact_invalid_input",
            "contact_invalid_shape",
            "contact_unsupported",
        ],
        &[range("margin", 0.0, 0.02)],
    ),
    c(
        "physics.sweep_contacts",
        r#"{ "shape": { "kind": "sphere", "radius": 0.5 }, "position": [0, 3, 0], "direction": [0, -1, 0], "max_distance": 10 }"#,
        &[
            "F0003",
            "contact_invalid_input",
            "contact_invalid_shape",
            "contact_unsupported",
        ],
        &[range("max_distance", 0.0, 1000000.0), range("margin", 0.0, 0.02)],
    ),
    c(
        "physics.signed_distance",
        r#"{ "shape": { "kind": "sphere", "radius": 0.5 }, "position": [0, 1.5, 0], "max_distance": 10 }"#,
        &[
            "F0003",
            "contact_invalid_input",
            "contact_invalid_shape",
            "contact_unsupported",
        ],
        &[range("max_distance", 0.0, 1000000.0)],
    ),
    c("physics.report_only", r#"{}"#, &["F0003"], &[]),
    c(
        "physics.report_only_set",
        r#"{ "groups": 0, "pairs": [] }"#,
        &["F0003", "contact_unknown_entity"],
        &[],
    ),
    c("terrain.display_displacement", r#"{}"#, &["F0003"], &[]),
    c(
        "terrain.set_display_displacement",
        r#"{ "waves": [{ "amplitude_m": 0.3, "wavelength_m": 12, "direction_deg": 45, "speed_m_s": 2 }], "time_s": 0 }"#,
        &["F0003"],
        &[items("waves", 4), range("time_s", -1.0e9, 1.0e9)],
    ),
    c(
        "terrain.displayed_height",
        r#"{ "at": [[0, 0], [10, -5]] }"#,
        &["F0003"],
        &[items("at", 64), range("time_s", -1.0e9, 1.0e9)],
    ),
    c(
        "world_displacement.set_waves",
        r#"{ "waves": [{ "center": [0, 0], "start_tick": 0, "speed": 20, "profile": { "kind": "bell", "half_width": 6 }, "max_height": 2, "ramp_up": 0.5, "ramp_down": 3 }] }"#,
        &["F0003"],
        &[items("waves", 256), range("cap", 1.0, 32.0)],
    ),
    c(
        "world_displacement.set_tick",
        r#"{ "tick": 120, "fraction": 0.5 }"#,
        &["F0003"],
        &[range("fraction", 0.0, 1.0)],
    ),
    c(
        "world_displacement.status",
        r#"{ "at": [[0, 0], [10, -5]] }"#,
        &["F0003"],
        &[items("at", 64)],
    ),
    // Grid hydraulic and anisotropic thermal erosion writing mask maps (ADR-15404).
    heavy(
        "terrain.erode_grid",
        r#"{ "resolution": 65, "iterations": 20, "seed": 1, "platform": "desktop", "out_dir": "terrain/erosion" }"#,
        &[
            "erosion_busy",
            "erosion_failed",
            "erosion_spawn_failed",
            "erosion_write_failed",
            "golden_path_denied",
            "limit_exceeded",
            "path_outside_project",
        ],
        &[
            range("resolution", 3.0, 65_535.0),
            range("iterations", 1.0, 10_000.0),
        ],
    ),
    heavy(
        "terrain.erode_thermal_aniso",
        r#"{ "resolution": 65, "iterations": 20, "dip": [1.0, 0.0], "talus_dip": 0.6, "talus_scarp": 1.2 }"#,
        &[
            "erosion_busy",
            "erosion_failed",
            "erosion_spawn_failed",
            "erosion_write_failed",
            "golden_path_denied",
            "limit_exceeded",
            "path_outside_project",
        ],
        &[
            range("resolution", 3.0, 65_535.0),
            range("iterations", 1.0, 10_000.0),
            items("dip", 2),
        ],
    ),
    // Spline and road-linked cut-and-fill corridors (ADR-16089, ADR-16096).
    c(
        "terrain.corridor_preview",
        r#"{ "points": [[-10.0, 6.0, 0.0], [10.0, 6.0, 0.0]], "profile": { "bed_half_width_left_m": 4.0, "bed_half_width_right_m": 4.0 } }"#,
        &[
            "F0003",
            "corridor_file_too_large",
            "corridor_invalid_profile",
            "corridor_invalid_spline",
            "corridor_parse_error",
            "corridor_profile_read",
            "corridor_road_entity_not_found",
            "corridor_road_invalid_path",
            "corridor_road_no_project",
            "corridor_road_not_found",
            "corridor_road_parse_error",
            "corridor_road_spline_not_found",
            "corridor_spline_not_found",
            "corridor_too_many_stations",
            "corridor_unsupported_version",
        ],
        &[],
    ),
    c(
        "terrain.corridor_apply",
        r#"{ "points": [[-10.0, 6.0, 0.0], [10.0, 6.0, 0.0]], "layer_name": "road_corridor" }"#,
        &[
            "F0003",
            "corridor_file_too_large",
            "corridor_invalid_profile",
            "corridor_invalid_spline",
            "corridor_mask_io",
            "corridor_parse_error",
            "corridor_profile_read",
            "corridor_road_entity_not_found",
            "corridor_road_invalid_path",
            "corridor_road_no_project",
            "corridor_road_not_found",
            "corridor_road_parse_error",
            "corridor_road_spline_not_found",
            "corridor_spline_not_found",
            "corridor_too_many_stations",
            "corridor_unsupported_version",
            "edit_layer_no_terrain",
        ],
        &[],
    ),
    c(
        "terrain.corridor_volumes",
        r#"{ "points": [[-10.0, 6.0, 0.0], [10.0, 6.0, 0.0]] }"#,
        &[
            "F0003",
            "corridor_file_too_large",
            "corridor_invalid_profile",
            "corridor_invalid_spline",
            "corridor_parse_error",
            "corridor_profile_read",
            "corridor_road_entity_not_found",
            "corridor_road_invalid_path",
            "corridor_road_no_project",
            "corridor_road_not_found",
            "corridor_road_parse_error",
            "corridor_road_spline_not_found",
            "corridor_spline_not_found",
            "corridor_too_many_stations",
            "corridor_unsupported_version",
        ],
        &[],
    ),
    // ECS-free replication byte profile (book/agents/net-external-replication.md, ADR-16395).
    c(
        "net.external_bandwidth",
        r#"{ "by": "field" }"#,
        &[
            "external_bad_params",
            "label_unknown",
            "net_not_server",
            "peer_unknown",
            "profile_off",
            "window_out_of_range",
        ],
        &[],
    ),
    c(
        "net.external_byte_profile",
        r#"{ "label": "sim", "window_ticks": 300 }"#,
        &[
            "dev_only",
            "external_bad_params",
            "label_unknown",
            "net_not_server",
            "window_out_of_range",
        ],
        &[],
    ),
    heavy(
        "physics.overlap_contacts_batch",
        r#"{ "queries": [{ "shape": { "kind": "sphere", "radius": 0.5 }, "position": [0, 0.4, 0] }] }"#,
        &[
            "F0003",
            "contact_invalid_input",
            "contact_invalid_shape",
            "contact_unsupported",
        ],
        &[range("margin", 0.0, 0.02)],
    ),
    c("project.brief", r#"{}"#, &["brief_unreadable"], &[]),
    // Input route trace (book/agents/ui-input.md, ADR-16405).
    c(
        "input.route_trace",
        r#"{"enable":true}"#,
        &["input_trace_bad_params", "input_trace_not_installed"],
        &[],
    ),
    c(
        "input.route_query",
        "{}",
        &[
            "input_trace_bad_params",
            "input_trace_not_installed",
            "input_trace_off",
        ],
        &[],
    ),
    c(
        "input.route_why",
        r#"{"action":"Jump"}"#,
        &[
            "input_trace_bad_params",
            "input_trace_not_installed",
            "input_trace_off",
            "unknown_action",
        ],
        &[],
    ),
    c("season.state", r#"{}"#, &["F0016"], &[]),
    c(
        "playtest.detect",
        r#"{"enable":["dead_control"],"params":{"window_frames":30}}"#,
        &["detect_unknown_kind"],
        &[items("enable", 16)],
    ),
    c("playtest.findings", r#"{"since_seq":0}"#, &[], &[]),
    heavy(
        "demo.screenshot_at",
        r#"{"tick":0,"width":64,"height":64}"#,
        &[
            "F0011",
            "demo_busy",
            "demo_no_demo",
            "demo_no_keyframe",
            "demo_not_installed",
            "demo_tick_out_of_range",
        ],
        &[
            range("tick", 0.0, 4294967295.0),
            range("width", 1.0, 4096.0),
            range("height", 1.0, 4096.0),
        ],
    ),
    // Per-client encode jobs of the last host tick (book/agents/net-encode-jobs.md, ADR-16441).
    c(
        "net.encode_jobs",
        r#"{}"#,
        &["encode_jobs_bad_params", "encode_jobs_unknown"],
        &[],
    ),
    // Voice-selection counters (ADR-16274, ADR-16443). No parameters and no error codes: a world
    // with no reconciled audio and no recorded pass returns the counters zeroed and `"ran": false`.
    // Keys: ran, candidates, scored, playing, stolen, active, culled, selection_only_ns, cap, workers.
    c("audio.voice_selection", r#"{}"#, &[], &[]),
    // Keyboard edges and keys held across focus (ADR-14498). F0002 is universal.
    c(
        "input.state",
        r#"{}"#,
        &["input_not_installed"],
        &[items("keys", 64)],
    ),
    c(
        "playtest.drive",
        r#"{"goal":{"position":[0.0,0.0,-4.0]},"timeout_frames":600}"#,
        &[
            "F0003",
            "F0013",
            "drive_busy",
            "drive_no_navmesh",
            "drive_stuck",
            "drive_timeout",
        ],
        &[range("timeout_frames", 1.0, 1000000.0)],
    ),
    c("playtest.drive_status", r#"{}"#, &[], &[]),
    c("playtest.drive_cancel", r#"{}"#, &[], &[]),
    c("scene.check", r#"{ "scope": "level" }"#, &[], &[]),
    c("tune.list", "{}", &[], &[]),
    c(
        "tune.get",
        r#"{"id":"weapon.sidearm.speed"}"#,
        &["tune_bad_params", "tune_unknown_id"],
        &[],
    ),
    c(
        "tune.set",
        r#"{"id":"weapon.sidearm.speed","value":400}"#,
        &[
            "tune_bad_params",
            "tune_editing_locked",
            "tune_kind_mismatch",
            "tune_out_of_range",
            "tune_unknown_id",
        ],
        &[],
    ),
    c(
        "tune.reset",
        "{}",
        &["tune_bad_params", "tune_editing_locked", "tune_unknown_id"],
        &[],
    ),
    c("tune.presets", "{}", &[], &[]),
    c(
        "tune.preset_apply",
        r#"{"name":"Shipped baseline"}"#,
        &[
            "tune_bad_params",
            "tune_editing_locked",
            "tune_kind_mismatch",
            "tune_out_of_range",
            "tune_preset_exists",
            "tune_preset_unknown",
            "tune_unknown_id",
        ],
        &[],
    ),
    c(
        "tune.preset_save",
        r#"{"name":"arcade","note":"snappier"}"#,
        &[
            "tune_bad_params",
            "tune_editing_locked",
            "tune_format",
            "tune_preset_exists",
            "tune_preset_reserved",
        ],
        &[],
    ),
    c("tune.diff", "{}", &[], &[]),
    c(
        "tune.save",
        r#"{"path":"../outside.tune.ron"}"#,
        &[
            "tune_bad_params",
            "tune_editing_locked",
            "tune_format",
            "tune_io",
            "tune_shipped_pinned",
        ],
        &[],
    ),
    c("tune.journal", "{}", &["tune_bad_params"], &[]),
    c(
        "tune.ab_record",
        r#"{"scenario":"nope","seconds":1}"#,
        &["tune_ab_feel", "tune_ab_scenario", "tune_bad_params", "tune_io"],
        &[],
    ),
    c("tune.panel_open", "{}", &["tune_bad_params"], &[]),
    c("tune.panel_close", "{}", &["tune_bad_params"], &[]),
    c("tune.panel_state", "{}", &["tune_bad_params"], &[]),
    c(
        "render.view_model",
        "{}",
        &["view_model_fov", "view_model_layers", "view_model_near"],
        &[],
    ),
    // Rain and grit on the lens (ADR-16458): F0003 without a camera.
    c("render.lens_weather", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_lens_weather",
        r#"{ "rain": 0.6, "grit": 0.0, "wipe_dir": [0.0, -1.0] }"#,
        &["F0003"],
        &[range("rain", 0.0, 1.0), range("grit", 0.0, 1.0)],
    ),
    heavy(
        "scatter.impostor_check",
        r#"{"tree":"shrub","grid":4,"cell":8,"image":16}"#,
        &[
            "F0003",
            "impostor_cell",
            "impostor_extras_invalid",
            "impostor_grid",
            "impostor_image",
            "impostor_plant",
            "impostor_tree",
            "procgen_plant_host_required",
        ],
        &[],
    ),
    // Runtime impact craters (ADR-15936, book/agents/terrain-crater.md).
    heavy(
        "terrain.carve_crater",
        r#"{ "center": [0.0, 0.0], "diameter_m": 90.0, "dry_run": true }"#,
        &[
            "F0003",
            "crater_bad_center",
            "crater_bad_depth",
            "crater_bad_ejecta",
            "crater_bad_foliage",
            "crater_bad_grass",
            "crater_bad_material",
            "crater_bad_radius",
            "crater_bad_scorch",
            "crater_too_many",
        ],
        &[items("center", 2)],
    ),
    c("terrain.crater_state", "{}", &[], &[]),
    heavy(
        "terrain.save_crater_state",
        r#"{ "path": "aftermath/impact.crater.bin" }"#,
        &[
            "F0003",
            "crater_carve_in_progress",
            "crater_state_decode",
            "crater_state_write",
        ],
        &[],
    ),
    heavy(
        "terrain.load_crater_state",
        r#"{ "path": "aftermath/impact.crater.bin", "immediate": true }"#,
        &[
            "F0003",
            "crater_state_decode",
            "crater_state_mismatch",
            "crater_state_read",
            "crater_state_version",
        ],
        &[],
    ),
    // Transactional runtime terrain deformation (ADR-16495, book/agents/terrain-deform.md).
    c(
        "terrain.deform_begin",
        r#"{ "region": { "kind": "full" } }"#,
        &["F0003", "deform_bad_region", "deform_tx_open"],
        &[],
    ),
    c(
        "terrain.deform_submit",
        r#"{ "op": "dig", "center": [0.0, 0.0], "radius_m": 2.0, "depth_m": 0.5, "falloff": "quadratic" }"#,
        &[
            "deform_bad_center",
            "deform_bad_depth",
            "deform_bad_iterations",
            "deform_bad_radius",
            "deform_bad_strength",
            "deform_no_tx",
            "deform_too_many_ops",
            "deform_tx_mismatch",
        ],
        &[items("center", 2), range("iterations", 1.0, 16.0)],
    ),
    heavy(
        "terrain.deform_commit",
        r#"{ "flush_collider": true }"#,
        &[
            "F0003",
            "deform_journal_full",
            "deform_map_mismatch",
            "deform_no_tx",
            "deform_tx_mismatch",
        ],
        &[],
    ),
    heavy(
        "terrain.deform_restore",
        r#"{ "point": 0, "flush_collider": true }"#,
        &[
            "F0003",
            "deform_bad_restore_point",
            "deform_map_mismatch",
            "deform_restore_before_baseline",
            "deform_tx_open",
        ],
        &[],
    ),
    c("terrain.deform_state", "{}", &[], &[]),
    heavy(
        "terrain.deform_save",
        r#"{ "path": "deform/session.rgtd", "mode": "journal" }"#,
        &[
            "F0003",
            "deform_blob_decode",
            "deform_io_write",
            "path_outside_project",
        ],
        &[],
    ),
    heavy(
        "terrain.deform_load",
        r#"{ "path": "deform/session.rgtd", "flush_collider": true }"#,
        &[
            "F0003",
            "deform_blob_decode",
            "deform_blob_version",
            "deform_io_read",
            "deform_journal_full",
            "deform_map_mismatch",
            "deform_tx_open",
            "path_outside_project",
        ],
        &[],
    ),
    // Far-field canopy density clipmap (ADR-16450).
    c(
        "render.canopy_medium",
        r#"{}"#,
        &["canopy_medium_renderer_missing"],
        &[],
    ),
    c(
        "render.set_canopy_medium",
        r#"{ "enabled": false, "levels": 2 }"#,
        &["canopy_medium_bad_params", "canopy_medium_renderer_missing"],
        &[],
    ),
    c("water.hull_floaters", r#"{}"#, &["F0003"], &[]),
    c("water.wetness", r#"{}"#, &["F0003"], &[]),
    c(
        "water.hull_step",
        r#"{"half":[0.5,0.25,0.2],"density":500,"steps":1,"dt":0.015625,"fluid_density":1025}"#,
        &["hull_water_bad_mesh", "hull_water_bad_params", "hull_water_steps"],
        &[],
    ),
    c(
        "physics.tincal_import",
        r#"{"document":{"format":"tincal-physics/1","bodies":{"shell":{"density":450.0,"hulls":[{"node":"collision_shell","volume":0.001}]}}}}"#,
        &[
            "tincal_physics_body",
            "tincal_physics_density",
            "tincal_physics_format",
            "tincal_physics_volume",
        ],
        &[],
    ),
    // Shoreline sand wetness, rock bands and footprint decals (ADR-16499).
    c("terrain.sand_wet", "{}", &[], &[]),
    c(
        "terrain.sand_wet_step",
        "{}",
        &["sand_wet_bad_params", "sand_wet_size"],
        &[
            range("time_s", -1.0e6, 1.0e9),
            range("slope", 0.0, 2.0),
            range("beach_slope", 0.0, 2.0),
            range("wave_height_m", 0.0, 20.0),
            range("period_s", 0.0, 60.0),
            range("tau_s", 0.001, 1.0e6),
            range("cell_m", 0.01, 100.0),
            range("width", 1.0, 1024.0),
            range("depth", 1.0, 1024.0),
        ],
    ),
    c(
        "terrain.sand_wet_write",
        "{}",
        &["sand_wet_bad_params", "sand_wet_size"],
        &[range("time_s", -1.0e6, 1.0e9)],
    ),
    c("terrain.sand_shade", "{}", &["sand_wet_bad_params"], &[]),
    c(
        "terrain.sand_footprint",
        "{}",
        &["sand_footprint_no_pool", "sand_wet_bad_params"],
        &[],
    ),
    // Far-field horizon panorama (ADR-16492).
    c("world.horizon_status", "{}", &[], &[]),
    c(
        "world.horizon_rebake",
        r#"{ "camera": [0, 10, 0] }"#,
        &["F0003"],
        &[items("camera", 3)],
    ),
    c(
        "wind.apply_preset",
        r#"{ "name": "trade" }"#,
        &["unknown_preset"],
        &[],
    ),
    c(
        "foliage.leaf_shade",
        r#"{ "positions": [[0, 0, 0], [1, 0, 0], [0, 1, 0]], "indices": [0, 1, 2] }"#,
        &["foliage_bad_mesh"],
        &[
            items("positions", 4096),
            items("indices", 12288),
            range("puff", -4.0, 4.0),
            range("ao_strength", 0.0, 4.0),
            range("normal_blend", 0.0, 4.0),
        ],
    ),
    c("render.upload_stats", r#"{}"#, &["F0003"], &[]),
    c("settings.list_tabs", r#"{}"#, &[], &[]),
    c(
        "settings.apply_preset",
        r#"{ "kind": "mood", "id": "clear_noon" }"#,
        &[
            "settings_bad_params",
            "settings_no_panel",
            "settings_unknown_preset",
        ],
        &[bytes("kind", 16), bytes("id", 64)],
    ),
    // Synthesized surf (book/agents/audio-surf.md, ADR-16501).
    c(
        "audio.surf_enable",
        r#"{"enabled":true,"gain":1.0,"voice_limit":32,"steal":"oldest"}"#,
        &["surf_bad_params", "surf_unavailable"],
        &[],
    ),
    c(
        "audio.surf_levels",
        "{}",
        &["surf_bad_params", "surf_unavailable"],
        &[],
    ),
    c(
        "audio.surf_voices",
        "{}",
        &["surf_bad_params", "surf_unavailable"],
        &[],
    ),
    // Moving-water wetness film (ADR-16544).
    c(
        "terrain.wave_wet",
        "{}",
        &["wave_wet_bad_params"],
        &[items("points", 64)],
    ),
    c(
        "terrain.wave_wet_set",
        "{}",
        &["wave_wet_bad_params", "wave_wet_size"],
        &[
            range("width", 1.0, 1024.0),
            range("rows", 1.0, 1024.0),
            range("origin_x", -1.0e6, 1.0e6),
            range("origin_z", -1.0e6, 1.0e6),
            range("cell_m", 0.01, 100.0),
        ],
    ),
    c(
        "terrain.wave_wet_step",
        "{}",
        &["wave_wet_bad_params", "wave_wet_live", "wave_wet_size"],
        &[
            range("frames", 1.0, 4096.0),
            range("dt", 0.0, 60.0),
            range("water_depth", 0.0, 1000.0),
            items("depths", 65_536),
            range("runup", 0.0, 1000.0),
            range("slope_deg", 0.0, 90.0),
            range("normal_y", 0.0, 1.0),
            range("rain", 0.0, 1.0),
            range("occlusion", 0.0, 1.0),
            range("weather", 0.0, 1.0),
            range("soften_m", 0.001, 100.0),
            range("open_water_y", -1.0e4, 1.0e4),
            range("ground_y", -1.0e4, 1.0e4),
        ],
    ),
    c("beach_lab.load", "{}", &["beach_lab_import"], &[]),
    heavy(
        "beach_lab.pebble_cost",
        r#"{ "count": 100, "steps": 8 }"#,
        &["beach_lab_bad_count", "beach_lab_bad_steps"],
        &[],
    ),
    heavy("beach_lab.crater_flood", "{}", &["beach_lab_flood"], &[]),
    c("beach_lab.driftwood", "{}", &["beach_lab_import"], &[]),
    c(
        "water.put_ripple",
        r#"{"pos":[1.0,0.0,2.0],"size":0.8,"strength":0.4}"#,
        &["water_ripple_bad_params"],
        &[],
    ),
    c("water.ripples", r#"{}"#, &[], &[]),
    c(
        "water.shallow_state",
        r#"{ "readback": false }"#,
        &["water_shallow_bad_params", "water_shallow_readback"],
        &[items("point", 2)],
    ),
    c(
        "water.shallow_set",
        r#"{ "enabled": true, "size": 256, "cell_size": 0.5, "manning": 0.03 }"#,
        &["water_shallow_bad_params", "water_shallow_no_plugin"],
        &[
            range("size", 32.0, 1024.0),
            range("cell_size", 0.1, 8.0),
            range("manning", 0.0, 1.0),
            range("max_substeps", 1.0, 32.0),
            items("borders", 4),
        ],
    ),
    c(
        "water.shallow_source",
        r#"{ "kind": "spring", "center": [12.0, -4.0], "radius": 2.0, "rate": 0.05 }"#,
        &[
            "water_shallow_bad_params",
            "water_shallow_no_plugin",
            "water_shallow_no_source",
        ],
        &[items("center", 2)],
    ),
    heavy(
        "water.shallow_sediment_bake",
        r#"{ "cap_m": 0.02 }"#,
        &[
            "water_shallow_bad_params",
            "water_shallow_bake",
            "water_shallow_no_plugin",
            "water_shallow_no_sediment",
            "water_shallow_no_terrain",
            "water_shallow_readback",
        ],
        &[range("cap_m", 0.0, 0.1)],
    ),
    c(
        "terrain.sand_config",
        "{}",
        &[
            "sand_bad_angle",
            "sand_bad_budget",
            "sand_bad_iterations",
            "sand_bad_material",
            "sand_bad_moisture",
            "sand_bad_rate",
        ],
        &[
            range("dry_repose_tan", 0.0, 63.0),
            range("wet_repose_tan", 0.0, 63.0),
            range("soaked_repose_tan", 0.0, 63.0),
            range("moisture", 0.0, 1.0),
            range("wet_at", 0.0, 1.0),
            range("soaked_at", 0.0, 1.0),
            range("iterations", 1.0, 64.0),
            range("rate", 0.0, 1.0),
            range("iterations_per_frame", 1.0, 64.0),
            range("max_cells_per_frame", 64.0, 16_777_216.0),
        ],
    ),
    heavy(
        "terrain.sand_relax",
        r#"{ "center": [0.0, 0.0], "radius_m": 2.0 }"#,
        &[
            "F0003",
            "deform_journal_full",
            "deform_map_mismatch",
            "deform_tx_open",
            "sand_bad_angle",
            "sand_bad_iterations",
            "sand_bad_moisture",
            "sand_bad_rate",
            "sand_bad_region",
        ],
        &[
            items("center", 2),
            range("dry_repose_tan", 0.0, 63.0),
            range("wet_repose_tan", 0.0, 63.0),
            range("soaked_repose_tan", 0.0, 63.0),
            range("moisture", 0.0, 1.0),
            range("wet_at", 0.0, 1.0),
            range("soaked_at", 0.0, 1.0),
            range("iterations", 1.0, 64.0),
            range("rate", 0.0, 1.0),
        ],
    ),
    c("terrain.sand_state", "{}", &[], &[]),
    heavy(
        "terrain.sand_wetness",
        r#"{ "moisture": 0.0 }"#,
        &["F0003", "sand_bad_moisture", "sand_bad_wetness"],
        &[
            range("moisture", 0.0, 1.0),
            range("rect_moisture", 0.0, 1.0),
            items("moisture_milli", 1024 * 1024),
        ],
    ),
    // Client pushed-prop prediction policy (book/agents/net-bodies.md, ADR-16963).
    c(
        "net.set_body_prediction",
        r#"{ "cap": 16, "depth": 2, "quiet_ticks": 20 }"#,
        &["net_body_prediction_out_of_range"],
        &[
            range("cap", 0.0, 256.0),
            range("depth", 0.0, 8.0),
            range("quiet_ticks", 1.0, 600.0),
        ],
    ),
    // Player-felt netcode status and metrics (book/agents/net-play-feel.md, ADR-17195).
    c("net.play_feel", r#"{}"#, &["play_feel_bad_params"], &[]),
    // Per-seat client health and slow-seat graceful degradation (book/agents/net-seat-health.md, ADR-17190).
    c(
        "net.seat_health",
        r#"{}"#,
        &[
            "seat_health_bad_params",
            "seat_health_unknown_endpoint",
            "seat_health_unknown_peer",
        ],
        &[range("peer", 0.0, 4294967295.0)],
    ),
    // Host-to-client rules transfer status (book/agents/pie-net.md, ADR-17231).
    c("net.rules_transfer", r#"{}"#, &["rules_transfer_bad_params"], &[]),
    heavy(
        "physics.decompose",
        r#"{ "asset": "props/bracket.glb#mesh/Bracket/primitive_0", "params": { "threshold": 0.05, "seed": 1234 } }"#,
        &["F0016"],
        &[],
    ),
    heavy(
        "asset.decompose",
        r#"{"clip":{"rest_positions":[[0,0,0],[1,0,0],[0,1,0]],"frames":[[[0,0,0],[1,0,0],[0,1,0]]]},"bone_count":1,"iterations":1}"#,
        &[
            "decompose_busy",
            "decompose_cancelled",
            "decompose_invalid_input",
            "decompose_limit",
            "decompose_numerical",
            "decompose_unavailable",
            "decompose_worker",
        ],
        &[
            range("bone_count", 1.0, 64.0),
            range("iterations", 1.0, 1000.0),
            range("max_influences", 1.0, 8.0),
        ],
    ),
    heavy(
        "sculpt.begin",
        r#"{"sphere":{"longitude":24,"latitude":25,"radius":1},"brush":{"kind":"draw","radius":0.2}}"#,
        &[
            "sculpt_busy",
            "sculpt_invalid_input",
            "sculpt_limit",
            "sculpt_state",
            "sculpt_topology",
        ],
        &[],
    ),
    heavy(
        "sculpt.stroke",
        r#"{"sample":{"center":[0,0,1],"normal":[0,0,1],"pressure":1,"delta":[0,0,0],"world_per_pixel":0.01}}"#,
        &[
            "sculpt_busy",
            "sculpt_invalid_input",
            "sculpt_limit",
            "sculpt_state",
            "sculpt_topology",
        ],
        &[],
    ),
    heavy(
        "sculpt.end",
        r#"{}"#,
        &[
            "sculpt_busy",
            "sculpt_invalid_input",
            "sculpt_limit",
            "sculpt_state",
            "sculpt_topology",
        ],
        &[],
    ),
    heavy(
        "sculpt.remesh",
        r#"{"voxel_size":0.08}"#,
        &[
            "sculpt_busy",
            "sculpt_invalid_input",
            "sculpt_limit",
            "sculpt_state",
            "sculpt_topology",
        ],
        &[],
    ),
    heavy(
        "sculpt.set_level",
        r#"{"level":1,"create":true}"#,
        &[
            "sculpt_busy",
            "sculpt_invalid_input",
            "sculpt_limit",
            "sculpt_state",
            "sculpt_topology",
        ],
        &[],
    ),
    heavy(
        "sculpt.undo",
        r#"{}"#,
        &[
            "sculpt_busy",
            "sculpt_invalid_input",
            "sculpt_limit",
            "sculpt_state",
            "sculpt_topology",
        ],
        &[],
    ),
    heavy(
        "sculpt.stats",
        r#"{}"#,
        &[
            "sculpt_busy",
            "sculpt_invalid_input",
            "sculpt_limit",
            "sculpt_state",
            "sculpt_topology",
        ],
        &[],
    ),
    heavy(
        "gen.remesh_uniform",
        r#"{"mesh":{"positions":[[0,0,0],[1,0,0],[0,1,0]],"uvs":[],"triangles":[[0,1,2]],"materials":[0]},"options":{"edge_length":1}}"#,
        &["gen_invalid_input", "gen_too_large", "geometry_invalid_params"],
        &[],
    ),
    heavy(
        "gen.remesh_adaptive",
        r#"{"mesh":{"positions":[[0,0,0],[1,0,0],[0,1,0]],"uvs":[],"triangles":[[0,1,2]],"materials":[0]},"options":{}}"#,
        &["gen_invalid_input", "gen_too_large", "geometry_invalid_params"],
        &[],
    ),
    heavy(
        "gen.fair",
        r#"{"mesh":{"positions":[[0,0,0],[1,0,0],[0,1,0]],"uvs":[],"triangles":[[0,1,2]],"materials":[0]},"options":{}}"#,
        &["gen_invalid_input", "gen_too_large", "geometry_invalid_params"],
        &[],
    ),
    heavy(
        "gen.fill_holes",
        r#"{"mesh":{"positions":[[1,1,1],[-1,-1,1],[-1,1,-1],[1,-1,-1]],"uvs":[],"triangles":[[0,1,3],[0,3,2],[1,2,3]],"materials":[0,0,0]},"options":{}}"#,
        &["gen_invalid_input", "gen_too_large", "geometry_invalid_params"],
        &[],
    ),
    heavy(
        "gen.curvature",
        r#"{"mesh":{"positions":[[0,0,0],[1,0,0],[0,1,0]],"uvs":[],"triangles":[[0,1,2]],"materials":[0]},"options":{}}"#,
        &["gen_invalid_input", "gen_too_large", "geometry_invalid_params"],
        &[],
    ),
    heavy(
        "gen.geodesic",
        r#"{"mesh":{"positions":[[0,0,0],[1,0,0],[0,1,0]],"uvs":[],"triangles":[[0,1,2]],"materials":[0]},"options":{"sources":[0]}}"#,
        &["gen_invalid_input", "gen_too_large", "geometry_invalid_params"],
        &[],
    ),
    heavy(
        "gen.decimate",
        r#"{"mesh":{"positions":[[0,0,0],[1,0,0],[0,1,0]],"uvs":[],"triangles":[[0,1,2]],"materials":[0]},"options":{"target_triangles":4}}"#,
        &["gen_invalid_input", "gen_too_large", "geometry_invalid_params"],
        &[],
    ),
    heavy(
        "splat.load",
        r#"{"path":"assets/capture.gsplat"}"#,
        &[
            "F0003",
            "splat_bad_param",
            "splat_busy",
            "splat_checksum",
            "splat_header",
            "splat_invalid_record",
            "splat_io",
            "splat_length",
            "splat_limit",
            "splat_thread",
            "splat_type",
            "splat_version",
        ],
        &[bytes("path", 4096)],
    ),
    c("splat.inspect", r#"{}"#, &[], &[]),
    c(
        "splat.set",
        r#"{"enabled":true,"max_splats":10000}"#,
        &["splat_bad_param"],
        &[range("max_splats", 0.0, 1000000.0)],
    ),
    heavy(
        "procgen.wfc_generate",
        r#"{ "rules": { "format_version": 1, "dimensions": 2, "tiles": [{ "name": "grass", "sockets": { "east": "0", "south": "0", "west": "0", "north": "0" } }] }, "size": [4, 4], "seed": 1 }"#,
        // Tile-set failures use the universal F0002 with a more specific data.reason.
        &[],
        &[items("fixed", 65_536), range("max_backtracks", 0.0, 1_000_000.0)],
    ),
    c(
        "fps_kit.state",
        "{}",
        &["fps_kit_bad_param", "fps_kit_no_rig"],
        &[],
    ),
    c(
        "fps_kit.set_params",
        r#"{ "eye_relief_m": 0.25, "ads": { "sway_scale": 0.25 } }"#,
        &["fps_kit_bad_param", "fps_kit_bad_pattern", "fps_kit_no_rig"],
        &[Limit::Range {
            param: "eye_relief_m",
            min: 0.02,
            max: 2.0,
        }],
    ),
    c(
        "fps_kit.action",
        r#"{ "aiming": true, "fire_shots": 1 }"#,
        &["fps_kit_bad_param", "fps_kit_no_rig", "fps_kit_unknown_montage"],
        &[Limit::Range {
            param: "fire_shots",
            min: 0.0,
            max: 1000.0,
        }],
    ),
    // Lava heat haze (ADR-16606): the render profile's strength.
    c("render.lava_heat_haze", r#"{}"#, &["F0003"], &[]),
    c(
        "render.set_lava_heat_haze",
        r#"{ "strength": 1.0 }"#,
        &["F0003", "lava_haze_bad_strength"],
        &[],
    ),
    heavy(
        "sim.resim",
        r#"{ "path": "saved/session.detlog", "window_ticks": 60 }"#,
        &[],
        &[range("window_ticks", 1.0, 10000.0)],
    ),
    // Tier-1 GPU physics status, mode switching, body tagging, coupling, and batched queries
    // (spec 146, ADR-15690, ADR-15780, ADR-16922).
    c("gpu_physics.status", r#"{}"#, &["bad_params"], &[]),
    c(
        "gpu_physics.set_mode",
        r#"{ "mode": "cpu" }"#,
        &["bad_params", "compute_unavailable", "lockstep_refused"],
        &[],
    ),
    c(
        "gpu_physics.tag_body",
        r#"{ "body": 0, "generation": 0 }"#,
        &[
            "bad_params",
            "body_cap",
            "lockstep_refused",
            "shape_unsupported",
            "unknown_body",
        ],
        &[],
    ),
    c(
        "gpu_physics.untag_body",
        r#"{ "body": 0, "generation": 0 }"#,
        &["bad_params", "lockstep_refused", "unknown_body"],
        &[],
    ),
    c(
        "gpu_physics.cast_rays",
        r#"{ "rays": [ { "origin": [0.0, 0.0, -5.0], "direction": [0.0, 0.0, 1.0], "max_distance": 10.0 } ] }"#,
        &[
            "bad_params",
            "body_cap",
            "compute_unavailable",
            "lockstep_refused",
        ],
        &[],
    ),
    c(
        "gpu_physics.shape_cast_batch",
        r#"{ "casts": [ { "shape": { "kind": "sphere", "radius": 0.5 }, "transform": { "position": [0.0, 0.0, -5.0] }, "displacement": [0.0, 0.0, 10.0] } ] }"#,
        &[
            "bad_params",
            "body_cap",
            "compute_unavailable",
            "lockstep_refused",
        ],
        &[],
    ),
    c(
        "gpu_physics.overlap_batch",
        r#"{ "queries": [ { "sphere": { "center": [0.0, 0.0, 0.0], "radius": 1.0 }, "max_hits": 16 } ] }"#,
        &[
            "bad_params",
            "body_cap",
            "compute_unavailable",
            "lockstep_refused",
        ],
        &[],
    ),
    c(
        "gpu_physics.take_results",
        r#"{ "token": "q_1" }"#,
        &[
            "bad_params",
            "compute_unavailable",
            "lockstep_refused",
            "results_not_ready",
            "unknown_token",
        ],
        &[],
    ),
    c(
        "gpu_physics.take_impulses",
        r#"{}"#,
        &["bad_params", "compute_unavailable", "lockstep_refused"],
        &[],
    ),
    c(
        "camera.zoom",
        r#"{ "from_mm": 24.0, "to_mm": 240.0, "duration_s": 4.0, "curve": "optical", "exposure_policy": "compensate_iso" }"#,
        &["F0003"],
        &[
            range("from_mm", 4.0, 2000.0),
            range("to_mm", 4.0, 2000.0),
            range("duration_s", 0.0, 600.0),
            range("target_ev100", -20.0, 30.0),
            range("min_focus_margin", 1.05, 10.0),
        ],
    ),
    c("camera.zoom_state", r#"{}"#, &["F0003"], &[]),
    c("camera.gimbal", r#"{}"#, &["F0003"], &[]),
    c(
        "camera.set_gimbal",
        r#"{ "aim_mode": "carrier_forward", "horizon_mode": "locked", "roll_limit_deg": [-45.0, 45.0] }"#,
        &["F0003"],
        &[
            range("bank_follow", 0.0, 1.0),
            range("max_bank_deg", 0.0, 180.0),
            range("soft_stop_deg", 0.0, 45.0),
            range("stabilization_speed", 0.0, 500.0),
            range("max_slew_rate_deg_s", 0.0, 36000.0),
        ],
    ),
    c(
        "camera.shock_wave",
        r#"{ "preset": "crater_blast", "origin": [0.0, 0.0, -343.0], "seed": 42 }"#,
        &["F0016"],
        &[
            range("translation_m", 0.0, 50.0),
            range("onset_s", 0.002, 2.0),
            range("tumble_decay_s", 0.05, 10.0),
            range("rattle_deg", 0.0, 90.0),
            range("rattle_freq_hz", 1.0, 60.0),
            range("rattle_decay_s", 0.02, 10.0),
            range("directional_kick", 0.0, 1.0),
            range("reference_distance_m", 0.1, 100000.0),
            range("speed_m_s", 1.0, 100000.0),
            range("channels", 0.0, 4294967295.0),
            range("falloff_radius_m", 0.1, 10000000.0),
        ],
    ),
    c(
        "drone.spawn",
        r#"{ "layout": "quad_x", "position": [0.0, 20.0, 0.0], "with_camera": true, "view_mode": "first_person" }"#,
        &[
            "F0003",
            "drone_invalid_config",
            "drone_invalid_layout",
            "drone_invalid_pose",
            "drone_invalid_view",
            "drone_no_rotors",
            "drone_singular_mixer",
            "drone_too_many_rotors",
        ],
        &[],
    ),
    c(
        "drone.command",
        r#"{ "entity": 4294967310, "mode": "stabilized", "boost": 0.5, "camera_view": "third_person" }"#,
        &["F0003", "drone_invalid_mode", "drone_invalid_view"],
        &[],
    ),
    c(
        "drone.apply_impulse",
        r#"{ "entity": 4294967310, "impulse": [0.0, 10.0, 120.0], "torque_impulse": [2.0, 0.5, 1.5] }"#,
        &["F0003", "drone_chassis_missing"],
        &[],
    ),
    c("drone.state", r#"{ "entity": 4294967310 }"#, &["F0003"], &[]),
    // Simulation-driven sound emitters and event hooks (ADR-15931, book/agents/sim-event-audio.md).
    c("audio.sim_events", r#"{}"#, &["F0013"], &[]),
    c(
        "audio.sim_events_set",
        r#"{ "enabled": true }"#,
        &[
            "F0013",
            "sim_sound_bad_param",
            "sim_sound_name",
            "sim_sound_not_installed",
            "sim_sound_parse",
            "sim_sound_value",
            "sim_sound_version",
        ],
        &[],
    ),
    c(
        "audio.fire_probe",
        r#"{ "fire_size_m": 2.0, "airspeed_m_s": 25.0, "steps": 60, "seed": 7 }"#,
        &["sim_sound_bad_param", "sim_sound_name", "sim_sound_value"],
        &[],
    ),
    c(
        "audio.cooling_probe",
        r#"{ "initial_temp_c": 450.0, "steps": 120, "time_constant_s": 10.0, "seed": 7 }"#,
        &["sim_sound_bad_param", "sim_sound_name", "sim_sound_value"],
        &[],
    ),
    c(
        "audio.trigger_sim_event",
        r#"{ "kind": "limb_creak", "bend_rad": 0.35, "bend_rate_rad_s": 0.4 }"#,
        &[
            "F0013",
            "sim_sound_bad_param",
            "sim_sound_not_installed",
            "sim_sound_unknown_kind",
        ],
        &[],
    ),
    // External foliage force sources and blowdown state (ADR-15928, book/agents/foliage-blowdown.md).
    c(
        "foliage.add_force_source",
        r#"{ "kind": "downwash_cone", "position": [0.0, 12.0, 0.0], "thrust_n": 10000.0 }"#,
        &["foliage_force_source_limit"],
        &[items("position", 3), items("axis", 3)],
    ),
    c(
        "foliage.remove_force_source",
        r#"{ "id": 1 }"#,
        &["F0003", "foliage_unknown_force_source"],
        &[],
    ),
    c("foliage.force_sources", r#"{}"#, &["F0003"], &[]),
    c(
        "foliage.blowdown_state",
        r#"{ "damaged_only": true, "limit": 32 }"#,
        &["F0003", "foliage_not_a_plant"],
        &[
            items("center", 3),
            range("limit", 1.0, 512.0),
            range("events_limit", 0.0, 256.0),
        ],
    ),
    // Multirotor audio (book/agents/rotor-audio.md, ADR-15930).
    c("audio.rotor_audio", r#"{}"#, &["F0003"], &[]),
    c(
        "audio.rotor_audio_set",
        r#"{ "entity": 4294967297, "preset": "quadcopter", "rotors": [{ "rpm": 6000, "load": 0.7 }, { "rpm": 6060, "load": 0.7 }], "jet_boost": 0.2, "airspeed_mps": 25, "budget": { "max_voices": 8 } }"#,
        &[
            "F0003",
            "rotor_audio_bad_config",
            "rotor_audio_bad_input",
            "rotor_audio_no_plugin",
            "rotor_audio_unknown_preset",
        ],
        &[
            bytes("preset", 64),
            range("blades", 1.0, 12.0),
            range("pole_count", 2.0, 64.0),
            range("rotor_count", 1.0, 8.0),
            items("rotors", 8),
            range("jet_boost", 0.0, 1.0),
            range("airspeed_mps", 0.0, 2000.0),
        ],
    ),
    c(
        "audio.rotor_audio_probe",
        r#"{ "preset": "quadcopter", "blades": 2, "pole_count": 14, "rotors": [{ "rpm": 6000, "load": 0.7 }, { "rpm": 6060, "load": 0.7 }], "jet_boost": 0.2, "airspeed_mps": 40, "render_ms": 20 }"#,
        &[
            "rotor_audio_bad_config",
            "rotor_audio_bad_input",
            "rotor_audio_unknown_preset",
        ],
        &[
            bytes("preset", 64),
            range("blades", 1.0, 12.0),
            range("pole_count", 2.0, 64.0),
            range("rotor_count", 1.0, 8.0),
            range("rpm", 0.0, 100000.0),
            range("load", 0.0, 1.0),
            items("rotors", 8),
            range("jet_boost", 0.0, 1.0),
            range("airspeed_mps", 0.0, 2000.0),
            range("render_ms", 0.0, 500.0),
        ],
    ),
    c("audio.supersonic_state", r#"{}"#, &["F0003", "F0013"], &[]),
    c(
        "audio.arrival_time",
        r#"{ "position": [-2000, 0, 1000], "velocity": [600, 0, 0], "body_length_m": 60 }"#,
        &["F0003", "F0013"],
        &[
            range("body_length_m", 0.0, 1000.0),
            range("temperature_c", -60.0, 60.0),
            range("relative_humidity_pct", 0.0, 100.0),
            range("pressure_kpa", 1.0, 200.0),
        ],
    ),
    c(
        "audio.set_supersonic",
        r#"{ "entity": 4294967301, "body_length_m": 20, "boom_gain": 1.0 }"#,
        &["F0003", "F0013"],
        &[
            range("body_length_m", 0.0, 1000.0),
            range("boom_gain", 0.0, 10.0),
            range("boom_max_distance_m", 0.0, 200000.0),
            range("max_history_secs", 1.0, 300.0),
            range("temperature_c", -60.0, 60.0),
            range("relative_humidity_pct", 0.0, 100.0),
            range("pressure_kpa", 1.0, 200.0),
        ],
    ),
    c(
        "vfx.far_flash",
        r#"{ "position": [0.0, 2000.0, -10000.0], "peak_radiance": 3200.0, "max_stop_down_ev": 3.5 }"#,
        &["F0016"],
        &[
            range("position", -1_000_000.0, 1_000_000.0),
            range("physical_radius_m", 0.25, 50_000.0),
            range("peak_radiance", 1.0, 12_000.0),
        ],
    ),
    c(
        "vfx.attached_trail",
        r#"{ "position": [0.0, 60.0, 0.0], "velocity": [150.0, -25.0, 0.0], "subframe_spawning": true, "heat_haze": true }"#,
        &["F0016"],
        &[
            range("position", -1_000_000.0, 1_000_000.0),
            range("velocity", -10_000.0, 10_000.0),
        ],
    ),
    c(
        "vfx.shock_ring",
        r#"{ "center": [0.0, 0.0, 0.0], "speed_mps": 343.0, "max_radius_m": 200.0, "distortion_px": 14.0 }"#,
        &["F0016"],
        &[
            range("center", -1_000_000.0, 1_000_000.0),
            range("speed_mps", 0.1, 10_000.0),
            range("charge_kg", 0.001, 1.0e7),
            range("max_radius_m", 0.5, 50_000.0),
        ],
    ),
    c(
        "vfx.impact_set",
        r#"{ "center": [0.0, 0.0, 0.0], "speed_mps": 343.0, "debris_budget": 32, "persistent_fire": true }"#,
        &["F0016"],
        &[
            range("center", -1_000_000.0, 1_000_000.0),
            range("speed_mps", 0.1, 10_000.0),
            range("charge_kg", 0.001, 1.0e7),
        ],
    ),
    c(
        "vfx.persistent_fire",
        r#"{ "center": [0.0, 0.0, 0.0], "fire_count": 5, "particle_budget": 480, "light_budget": 4 }"#,
        &["F0016"],
        &[
            range("center", -1_000_000.0, 1_000_000.0),
            range("scatter_radius_m", 0.0, 500.0),
        ],
    ),
    c("vfx.impact_state", r#"{}"#, &["F0016"], &[]),
    // Off-screen water reflections (ADR-15932).
    c("water.reflections", "{}", &[], &[]),
    c(
        "water.set_reflections",
        r#"{ "enabled": true, "mode": "auto" }"#,
        &[
            "F0003",
            "water_reflection_invalid_mode",
            "water_reflection_out_of_range",
        ],
        &[
            range("resolution_scale", 0.0625, 1.0),
            range("max_distance", 0.0, 10_000.0),
            range("clip_plane_bias", 0.0, 2.0),
            range("max_draw_distance", 1.0, 10_000.0),
        ],
    ),
    c(
        "text.font_coverage",
        r#"{ "locale": "bn" }"#,
        &["bad_locale", "bad_text", "text_too_long", "ui_not_installed"],
        &[bytes("locale", 64), bytes("text", 16384)],
    ),
    c("game2d.get", r#"{}"#, &["F0003"], &[]),
    c(
        "atlas.pack_report",
        r#"{ "atlas": "hero" }"#,
        &["atlas_bad_params", "atlas_not_loaded"],
        &[],
    ),
    c(
        "light2d.list",
        r#"{ "limit": 500 }"#,
        &["light2d_bad_params"],
        &[],
    ),
    c(
        "light2d.get",
        r#"{ "entity": 4294967301 }"#,
        &["light2d_bad_params", "light2d_not_light"],
        &[],
    ),
    c(
        "light2d.occluders",
        r#"{}"#,
        &["F0003", "light2d_bad_params", "occluder_bad_polygon"],
        &[],
    ),
    c(
        "project.seat",
        r#"{}"#,
        &[
            "seat_grant_revoked",
            "seat_grant_scope",
            "seat_invalid",
            "seat_io",
            "seat_off",
        ],
        &[],
    ),
    c(
        "project.seat_set",
        r#"{"seat":"assist"}"#,
        &[
            "seat_invalid",
            "seat_io",
            "seat_lowered",
            "seat_off",
            "seat_owner_only",
        ],
        &[],
    ),
    heavy(
        "hair.groom_import",
        r#"{ "source": "assets/hair/hero.glb", "output": "assets/hair/hero.groom.ron", "dry_run": true }"#,
        &[
            "groom_bad_path",
            "groom_gltf",
            "groom_importer_unavailable",
            "groom_invalid",
            "groom_io",
            "groom_no_guides",
            "groom_parse",
            "groom_version",
            "groom_wrong_extension",
        ],
        &[],
    ),
    c(
        "hair.groom_get",
        r#"{ "path": "assets/hair/hero.groom.ron", "include_guides": true }"#,
        &[
            "groom_bad_path",
            "groom_invalid",
            "groom_io",
            "groom_parse",
            "groom_version",
            "groom_wrong_extension",
        ],
        &[],
    ),
    heavy(
        "mesh.boolean",
        r#"{ "a": { "entity": 1 }, "b": { "asset": "meshes/cutter.glb" }, "op": "difference" }"#,
        &[
            "mesh_boolean_asset",
            "mesh_boolean_busy",
            "mesh_boolean_entity",
            "mesh_boolean_failed",
            "mesh_boolean_input",
            "mesh_boolean_limit",
        ],
        &[],
    ),
    c(
        "hair.sim_get",
        r#"{ "entity": 4294967297, "guide": 0 }"#,
        &["F0003"],
        &[],
    ),
    c(
        "hair.sim_set",
        r#"{ "entity": 4294967297, "stiffness": 0.1, "colliders": [{ "offset": [0, 1.6, 0], "radius": 0.1 }] }"#,
        &["F0003", "hair_sim_not_installed"],
        &[
            range("step_hz", 15.0, 240.0),
            range("stiffness", 0.0, 1.0),
            range("tip_stiffness", 0.0, 1.0),
            range("damping", 0.0, 1.0),
            range("air_drag", 0.0, 100.0),
            range("gravity", -1000.0, 1000.0),
            range("rest_down", -1000.0, 1000.0),
            range("hit_radius", 0.0, 0.1),
            range("teleport_distance", 0.001, 1.0e6),
            range("wind_scale", 0.0, 100.0),
            items("colliders", 32),
        ],
    ),
    heavy(
        "nav.flight_build",
        r#"{ "boxes": [{ "min": [0.0, 0.0, 0.0], "max": [32.0, 1.0, 32.0] }], "voxel_size": 1.0, "tile_voxels": 32, "agent_radius": 0.5 }"#,
        &[
            "F0003",
            "nav_flight_invalid_params",
            "nav_flight_invalid_region",
            "nav_flight_memory_budget",
            "nav_flight_no_geometry",
            "nav_flight_no_octree",
            "nav_flight_too_many_tiles",
        ],
        &[
            range("voxel_size", 0.1, 10.0),
            range("tile_voxels", 8.0, 64.0),
            range("agent_radius", 0.0, 50.0),
            range("threads", 1.0, 16.0),
        ],
    ),
    c(
        "nav.flight_path",
        r#"{ "from": [4.0, 8.0, 4.0], "to": [28.0, 8.0, 28.0], "min_altitude": 2.0, "max_altitude": 24.0 }"#,
        &[
            "F0003",
            "nav_flight_invalid_query",
            "nav_flight_no_det_octree",
            "nav_flight_no_octree",
        ],
        &[
            range("snap_radius", 0.0, 1000.0),
            range("max_expansions", 1.0, 1_000_000.0),
            range("smooth_iterations", 0.0, 8.0),
            range("budget_per_step", 1.0, 100_000.0),
        ],
    ),
    c("nav.flight_status", r#"{}"#, &[], &[]),
    c("render.get_webvg", r#"{}"#, &[], &[]),
    c("render.set_webvg", r#"{"enabled": false}"#, &[], &[]),
    c(
        "presenter.start",
        r#"{ "speed": 0.5 }"#,
        &[
            "presenter_bad_params",
            "presenter_bad_speed",
            "presenter_not_mounted",
        ],
        &[],
    ),
    c("presenter.stop", "{}", &["presenter_not_mounted"], &[]),
    c(
        "presenter.pause",
        r#"{ "paused": true }"#,
        &["presenter_bad_params", "presenter_not_mounted", "presenter_off"],
        &[],
    ),
    c(
        "presenter.step",
        "{}",
        &["presenter_not_mounted", "presenter_off"],
        &[],
    ),
    c(
        "presenter.set_speed",
        r#"{ "speed": 0.25 }"#,
        &[
            "presenter_bad_params",
            "presenter_bad_speed",
            "presenter_not_mounted",
        ],
        &[],
    ),
    c(
        "presenter.caption",
        r#"{ "text": "Add a light to the courtyard", "why": "the corner reads too dark", "target": "outliner" }"#,
        &["presenter_bad_params", "presenter_not_mounted", "presenter_off"],
        &[bytes("text", 1024), bytes("why", 1024), bytes("target", 1024)],
    ),
    c(
        "presenter.record_preset",
        r#"{ "preset": "vertical", "scale": 2 }"#,
        &[
            "presenter_bad_params",
            "presenter_not_mounted",
            "presenter_recording",
        ],
        &[range("scale", 0.5, 4.0)],
    ),
    c(
        "presenter.record_start",
        r#"{ "path": "recordings/tour.webm", "fps": 30 }"#,
        &[
            "presenter_bad_params",
            "presenter_not_mounted",
            "presenter_off",
            "presenter_record_failed",
            "presenter_record_file_exists",
            "presenter_record_unavailable",
            "presenter_recording",
        ],
        &[range("fps", 1.0, 60.0)],
    ),
    c(
        "presenter.record_profile",
        r#"{ "profile": "tutorial", "preset": "1080p", "idle_cursor_s": 2 }"#,
        &[
            "presenter_bad_params",
            "presenter_not_mounted",
            "presenter_recording",
            "record_profile_unknown",
        ],
        &[range("idle_cursor_s", 0.5, 60.0), range("lease_s", 1.0, 3600.0)],
    ),
    c(
        "presenter.record_hold",
        r#"{ "seconds": 2.5 }"#,
        &[
            "presenter_bad_params",
            "presenter_not_mounted",
            "presenter_not_recording",
        ],
        &[range("seconds", 0.0, 60.0)],
    ),
    c(
        "presenter.record_stop",
        "{}",
        &[
            "presenter_not_mounted",
            "presenter_not_recording",
            "presenter_record_failed",
            "presenter_record_no_frames",
            "presenter_record_unavailable",
            "record_privacy_violation",
        ],
        &[],
    ),
    heavy(
        "capture.start",
        r#"{ "out": "saved/take1.mkv", "width": 2560, "height": 1440, "fps": 60, "codec": "auto", "audio": true, "record_inputs": true }"#,
        &[
            "F0019",
            "capture_already_running",
            "capture_audio_unavailable",
            "capture_bad_audio_rate",
            "capture_bad_fps",
            "capture_bad_pacing",
            "capture_bad_params",
            "capture_bad_queue_depth",
            "capture_bad_ring_depth",
            "capture_bad_size",
            "capture_codec_patented",
            "capture_codec_unknown",
            "capture_container_unsupported",
            "capture_encoder_start",
            "capture_encoder_unavailable",
            "capture_inputs_busy",
            "capture_inputs_unavailable",
            "capture_io",
            "capture_no_renderer",
        ],
        &[
            range("width", 16.0, 8192.0),
            range("height", 16.0, 8192.0),
            range("fps", 1.0, 1000000.0),
            range("fps_den", 1.0, 100000.0),
            range("ring_depth", 2.0, 16.0),
            range("queue_depth", 2.0, 180.0),
            items("input_actions", 256),
        ],
    ),
    c(
        "capture.stop",
        r#"{}"#,
        &[
            "capture_encode_failed",
            "capture_frames_dropped",
            "capture_inputs_unavailable",
            "capture_io",
            "capture_not_running",
        ],
        &[],
    ),
    c("capture.status", r#"{}"#, &[], &[]),
    // Real-time callback counters (book/agents/audio-rt-stats.md).
    c("audio.rt_stats", "{}", &["F0013"], &[]),
    // Audio editor tools: WSOLA shuttle, reverse scrub and float32 WAV headroom (ADR-16853).
    heavy(
        "audio.editor_tools",
        r#"{ "operation": "float_wav_roundtrip", "gain_db": 6.0, "frames": 256 }"#,
        &[
            "audio_editor_bad_op",
            "shuttle_channels",
            "shuttle_empty",
            "shuttle_sample_rate",
            "shuttle_speed",
            "shuttle_window",
        ],
        &[
            range("speed", -4.0, 4.0),
            range("hz", 20.0, 8000.0),
            range("secs", 0.1, 2.0),
            range("window_secs", 0.001, 2.0),
            range("fade_secs", 0.0, 0.5),
            range("gain_db", -60.0, 24.0),
            items("samples", 65536),
            items("jkl", 64),
        ],
    ),
    c(
        "terrain.imprint_config",
        r#"{ "enabled": true, "materials": { "sand": { "firmness_pa": 1500.0 } } }"#,
        &["imprint_config_out_of_range"],
        &[
            range("sink_rate_m_per_s", 0.001, 100.0),
            range("rim_width_m", 0.01, 64.0),
            range("slip_full_speed_m_per_s", 0.001, 100.0),
            range("relax_iterations_per_step", 1.0, 64.0),
            range("relax_max_cells_per_step", 64.0, 16_777_216.0),
            range("publish_awake_steps", 0.0, 3600.0),
        ],
    ),
    c("terrain.imprint_state", "{}", &[], &[]),
    c("sky.aurora_get", r#"{}"#, &[], &[]),
    c(
        "sky.aurora_set",
        r#"{ "preset": "night", "intensity_kr": 20 }"#,
        &["aurora_bad_color", "aurora_bad_preset"],
        &[
            Limit::Range {
                param: "intensity_kr",
                min: 0.0,
                max: 100.0,
            },
            Limit::Range {
                param: "band_latitude_deg",
                min: -90.0,
                max: 90.0,
            },
            Limit::Range {
                param: "direction_deg",
                min: -360.0,
                max: 360.0,
            },
            Limit::Range {
                param: "speed",
                min: 0.0,
                max: 2.0,
            },
            Limit::Range {
                param: "time_s",
                min: 0.0,
                max: 86_400.0,
            },
            Limit::Range {
                param: "color_mix",
                min: 0.0,
                max: 8.0,
            },
        ],
    ),
    c(
        "water.floater_compare",
        r#"{ "entity": 1 }"#,
        &[
            "floater_compare_entity",
            "floater_compare_hull",
            "floater_compare_mass",
            "floater_compare_trial",
        ],
        &[],
    ),
];

/// Contracts of the built-in extension methods (ADR-1809): the `curves.*`, `chooser.*`,
/// `abilities.*`, `physics.cloth_*`, `render.breadcrumbs` and `telemetry.*` trace methods
/// (ADR-2307) and the `update.*` methods (ADR-14850) that `AgentPlugin` installs on the world's
/// `AgentExtension` (see `regia_agent::install_builtin_extensions`). They are not in
/// [`crate::schema::METHODS`], so they are kept apart from [`CONTRACTS`]; their lowercase codes are
/// documented on their book pages (`book/agents/curve-tables.md`, `choosers.md`, `abilities.md`,
/// `cloth.md`), which `cargo xtask agent-coverage` checks.
pub const EXTENSION_CONTRACTS: &[MethodContract] = &[
    c("curves.list", r#"{}"#, &[], &[]),
    c(
        "curves.describe",
        r#"{ "path": "tables/falloff.curves.ron" }"#,
        &["F0003", "bad_value", "curve_table_not_found"],
        &[],
    ),
    c(
        "curves.get",
        r#"{ "path": "tables/falloff.curves.ron", "name": "falloff" }"#,
        &["F0003", "bad_value", "curve_not_found", "curve_table_not_found"],
        &[],
    ),
    c(
        "curves.sample",
        r#"{ "path": "tables/falloff.curves.ron", "name": "falloff", "x": 12.5 }"#,
        &["F0003", "bad_value", "curve_not_found", "curve_table_not_found"],
        &[],
    ),
    c(
        "curves.set_key",
        r#"{ "path": "tables/falloff.curves.ron", "name": "falloff", "x": 5.0, "y": 0.9 }"#,
        &[
            "F0003",
            "bad_value",
            "curve_bad_number",
            "curve_not_found",
            "curve_table_not_found",
            "validation_failed",
        ],
        &[],
    ),
    c(
        "curves.remove_key",
        r#"{ "path": "tables/falloff.curves.ron", "name": "falloff", "x": 5.0 }"#,
        &[
            "F0003",
            "bad_value",
            "curve_empty",
            "curve_not_found",
            "curve_table_not_found",
            "key_not_found",
        ],
        &[],
    ),
    c(
        "curves.set_curve",
        r#"{ "path": "tables/falloff.curves.ron", "name": "ramp", "keys": [[0, 0], [1, 2]], "post": "linear" }"#,
        &[
            "F0003",
            "bad_value",
            "curve_bad_name",
            "curve_bad_number",
            "curve_duplicate_name",
            "curve_duplicate_x",
            "curve_empty",
            "curve_table_not_found",
            "curve_unsorted_x",
            "validation_failed",
        ],
        &[],
    ),
    c(
        "curves.delete",
        r#"{ "path": "tables/falloff.curves.ron", "name": "ramp" }"#,
        &["F0003", "bad_value", "curve_not_found", "curve_table_not_found"],
        &[],
    ),
    c(
        "curves.validate",
        r#"{ "path": "tables/falloff.curves.ron" }"#,
        &["F0003", "bad_value", "curve_table_not_found"],
        &[],
    ),
    c(
        "curves.export",
        r#"{ "path": "tables/falloff.curves.ron", "format": "csv" }"#,
        &["F0003", "bad_value", "curve_table_not_found", "read_only_asset"],
        &[],
    ),
    c(
        "curves.import",
        r#"{ "path": "tables/falloff.curves.ron", "csv": "name,0,10\na,1,0\n" }"#,
        &[
            "F0003",
            "bad_value",
            "curve_bad_file",
            "curve_csv_ragged",
            "curve_table_not_found",
            "validation_failed",
        ],
        &[],
    ),
    c("chooser.list", r#"{}"#, &[], &[]),
    c(
        "chooser.describe",
        r#"{ "path": "choosers/hit.chooser.ron" }"#,
        &["F0003", "bad_value", "chooser_not_found"],
        &[],
    ),
    c(
        "chooser.get",
        r#"{ "path": "choosers/hit.chooser.ron", "row": "front" }"#,
        &["F0003", "bad_value", "chooser_not_found", "row_not_found"],
        &[],
    ),
    c(
        "chooser.set_cell",
        r#"{ "path": "choosers/hit.chooser.ron", "row": "front", "column": "angle", "value": [-45.0, 45.0] }"#,
        &[
            "F0003",
            "bad_value",
            "chooser_bad_cell",
            "chooser_not_found",
            "column_not_found",
            "row_not_found",
            "validation_failed",
        ],
        &[],
    ),
    c(
        "chooser.set_row",
        r#"{ "path": "choosers/hit.chooser.ron", "row": "back", "result": { "asset": "anim/hit_back.montage.ron" } }"#,
        &[
            "F0003",
            "bad_value",
            "chooser_not_found",
            "chooser_result_type_mismatch",
            "column_not_found",
            "row_not_found",
            "validation_failed",
        ],
        &[],
    ),
    c(
        "chooser.remove_row",
        r#"{ "path": "choosers/hit.chooser.ron", "row": "back" }"#,
        &[
            "F0003",
            "bad_value",
            "chooser_not_found",
            "row_not_found",
            "validation_failed",
        ],
        &[],
    ),
    c(
        "chooser.set_column",
        r#"{ "path": "choosers/hit.chooser.ron", "column": { "id": "armed", "input": "armed", "kind": "Bool" } }"#,
        &[
            "F0003",
            "bad_value",
            "chooser_kind_mismatch",
            "chooser_not_found",
            "chooser_unknown_input",
            "column_not_found",
            "validation_failed",
        ],
        &[],
    ),
    c(
        "chooser.remove_column",
        r#"{ "path": "choosers/hit.chooser.ron", "column": "armed" }"#,
        &[
            "F0003",
            "bad_value",
            "chooser_not_found",
            "column_not_found",
            "validation_failed",
        ],
        &[],
    ),
    c(
        "chooser.set_options",
        r#"{ "path": "choosers/hit.chooser.ron", "mode": "weighted", "recency": { "window": 2, "penalty": 0.25 } }"#,
        &[
            "F0003",
            "bad_value",
            "chooser_bad_number",
            "chooser_not_found",
            "chooser_result_type_mismatch",
            "unknown_input",
            "validation_failed",
        ],
        &[],
    ),
    c(
        "chooser.validate",
        r#"{ "path": "choosers/hit.chooser.ron" }"#,
        &["F0003", "bad_value", "chooser_not_found"],
        &[],
    ),
    c(
        "chooser.evaluate",
        r#"{ "path": "choosers/hit.chooser.ron", "context": { "angle": 30.0 }, "seed": 7, "trace": "brief" }"#,
        &[
            "F0003",
            "bad_context",
            "bad_value",
            "chooser_not_found",
            "unknown_input",
        ],
        &[],
    ),
    c(
        "chooser.evaluate_binding",
        r#"{ "entity": 4294967300 }"#,
        &[
            "F0003",
            "bad_value",
            "binding_not_found",
            "chooser_not_found",
            "provider_not_found",
        ],
        &[],
    ),
    c("chooser.trace", r#"{ "site": "hit", "limit": 8 }"#, &[], &[]),
    c(
        "chooser.export",
        r#"{ "path": "choosers/hit.chooser.ron" }"#,
        &["F0003", "bad_value", "chooser_not_found", "read_only_asset"],
        &[],
    ),
    c("abilities.list", r#"{}"#, &["F0003", "entity_not_found"], &[]),
    c(
        "abilities.inspect",
        r#"{ "entity": 4294967300 }"#,
        &["F0003", "entity_not_found", "unknown_attribute"],
        &[],
    ),
    c(
        "abilities.check",
        r#"{ "entity": 4294967300, "grant": 1 }"#,
        &["F0003", "entity_not_found", "grant_not_found"],
        &[],
    ),
    c(
        "abilities.grant",
        r#"{ "entity": 4294967300, "ability": "abilities/fire_bolt.ability.ron", "level": 2 }"#,
        &[
            "F0003",
            "asset_not_found",
            "bad_value",
            "entity_not_found",
            "grant_limit",
            "reference_missing",
        ],
        &[],
    ),
    c(
        "abilities.revoke",
        r#"{ "entity": 4294967300, "grant": 1 }"#,
        &["F0003", "entity_not_found", "grant_not_found"],
        &[],
    ),
    c(
        "abilities.activate",
        r#"{ "entity": 4294967300, "grant": 1 }"#,
        &[
            "F0003",
            "bad_query",
            "bad_value",
            "entity_not_found",
            "grant_not_found",
        ],
        &[],
    ),
    c(
        "abilities.charge",
        r#"{ "entity": 4294967300, "grant": 1 }"#,
        &["F0003", "entity_not_found", "grant_not_found"],
        &[],
    ),
    c(
        "abilities.end",
        r#"{ "entity": 4294967300, "grant": 1 }"#,
        &["F0003", "entity_not_found", "grant_not_found"],
        &[],
    ),
    c(
        "abilities.cancel",
        r#"{ "entity": 4294967300, "grant": 1 }"#,
        &["F0003", "entity_not_found", "grant_not_found", "not_cancelable"],
        &[],
    ),
    c(
        "abilities.signal",
        r#"{ "entity": 4294967300, "tag": "Event.Hit", "amount": 12.0 }"#,
        &["F0003", "bad_query", "entity_not_found"],
        &[],
    ),
    c(
        "abilities.apply_effect",
        r#"{ "target": 4294967300, "effect": "effects/burn.effect.ron", "level": 1 }"#,
        &[
            "F0003",
            "asset_not_found",
            "effect_not_found",
            "entity_not_found",
            "no_attributes",
            "reference_missing",
        ],
        &[],
    ),
    c(
        "abilities.remove_effect",
        r#"{ "entity": 4294967300, "query": "Has(\"Status.Burning\")" }"#,
        &["F0003", "bad_query", "effect_not_found", "entity_not_found"],
        &[],
    ),
    c(
        "abilities.set_base",
        r#"{ "entity": 4294967300, "attribute": "health", "base": 40.0 }"#,
        &[
            "F0003",
            "attribute_derived",
            "attribute_not_finite",
            "entity_not_found",
            "no_attributes",
            "unknown_attribute",
        ],
        &[],
    ),
    c(
        "abilities.add_attributes",
        r#"{ "entity": 4294967300, "asset": "attributes/hero.attrs.ron" }"#,
        &["F0003", "asset_not_found", "entity_not_found", "format_too_new"],
        &[],
    ),
    c(
        "abilities.cues",
        r#"{ "since_tick": 120, "limit": 16 }"#,
        &[],
        &[],
    ),
    c(
        "abilities.validate",
        r#"{ "path": "abilities/fire_bolt.ability.ron" }"#,
        &["F0003", "asset_not_found"],
        &[],
    ),
    c("abilities.stats", r#"{}"#, &[], &[]),
    c("abilities.state_hash", r#"{}"#, &[], &[]),
    c("abilities.net_status", r#"{}"#, &[], &[]),
    c("physics.cloth_stats", r#"{ "name": "banner" }"#, &["F0003"], &[]),
    c(
        "physics.cloth_inspect",
        r#"{ "target": { "name": "banner" }, "particles": { "from": 0, "count": 8 } }"#,
        &[
            "F0003",
            "cloth_bad_param",
            "cloth_not_found",
            "cloth_particle_out_of_range",
        ],
        &[],
    ),
    c(
        "physics.cloth_set_params",
        r#"{ "target": { "name": "banner" }, "patch": { "damping": 0.1 } }"#,
        &[
            "F0003",
            "cloth_bad_param",
            "cloth_fabric_unknown",
            "cloth_gpu_unavailable",
            "cloth_not_found",
            "cloth_plugin_missing",
            "clothnet_hash_mismatch",
            "clothnet_invalid",
            "clothnet_unsupported_version",
            "unknown_cloth_preset",
        ],
        &[],
    ),
    c(
        "physics.cloth_pin",
        r#"{ "target": { "name": "banner" }, "particles": [0, 1] }"#,
        &[
            "F0003",
            "cloth_bad_param",
            "cloth_not_found",
            "cloth_particle_out_of_range",
            "cloth_plugin_missing",
        ],
        &[],
    ),
    c(
        "physics.cloth_unpin",
        r#"{ "target": { "name": "banner" }, "particles": [0, 1], "inv_mass": 1.0 }"#,
        &[
            "F0003",
            "cloth_bad_param",
            "cloth_non_finite",
            "cloth_not_found",
            "cloth_particle_out_of_range",
            "cloth_plugin_missing",
        ],
        &[],
    ),
    c(
        "physics.cloth_wind",
        r#"{ "target": { "name": "banner" }, "velocity": [3.0, 0.0, 0.0] }"#,
        &[
            "F0003",
            "cloth_bad_param",
            "cloth_non_finite",
            "cloth_not_found",
            "cloth_plugin_missing",
        ],
        &[],
    ),
    c(
        "physics.cloth_step",
        r#"{ "target": { "name": "banner" }, "count": 60 }"#,
        &[
            "F0003",
            "cloth_bad_param",
            "cloth_not_found",
            "cloth_plugin_missing",
            "cloth_step_count_too_large",
        ],
        &[],
    ),
    c(
        "physics.cloth_reset",
        r#"{ "target": { "name": "banner" } }"#,
        &[
            "F0003",
            "cloth_bad_param",
            "cloth_not_found",
            "cloth_plugin_missing",
        ],
        &[],
    ),
    c(
        "physics.cloth_edit_map",
        r#"{ "asset": "cape", "map": "reach", "edit": { "op": "set", "vertices": [[0, 0.0]] } }"#,
        &[
            "F0003",
            "cloth_bad_param",
            "cloth_map_size_mismatch",
            "cloth_negative",
            "cloth_non_finite",
            "cloth_not_found",
            "cloth_particle_out_of_range",
        ],
        &[],
    ),
    c("physics.cloth_presets", "{}", &[], &[]),
    c(
        "physics.cloth_set_layers",
        r#"{ "target": { "name": "banner" }, "range": { "from": 0, "count": 8 }, "layer": 1 }"#,
        &[
            "F0003",
            "cloth_bad_param",
            "cloth_not_found",
            "cloth_particle_out_of_range",
            "cloth_plugin_missing",
        ],
        &[],
    ),
    c(
        "physics.cloth_health",
        r#"{ "target": { "name": "banner" } }"#,
        &["F0003", "cloth_bad_param", "cloth_not_found"],
        &[],
    ),
    c(
        "physics.cloth_preview",
        r#"{ "garment": "(format_version: 1, name: \"patch\", solver: Xpbd, layers: [(name: \"cloth\", sim_mesh: (source: \"patch.glb\", node: \"Patch\"), pattern_rest: RestMesh3d, rest_dihedrals: Flat, layer_index: 0, maps: { \"pin\": Sparse(default: 0.0, entries: [(0, 1.0), (1, 1.0)]) })])", "meshes": [{ "positions": [[0, 0, 0], [0.2, 0, 0], [0, 0, 0.2]], "triangles": [[0, 2, 1]] }], "steps": 60 }"#,
        &[
            "cloth_bad_param",
            "cloth_fabric_unknown",
            "cloth_negative",
            "cloth_non_finite",
            "cloth_pose_size_mismatch",
            "cloth_preview_too_large",
            "cloth_sew_no_seams",
            "garment_asset_invalid",
            "garment_bad_layer",
            "garment_bad_pattern",
            "garment_bad_stitch",
            "garment_bind_no_skeleton",
            "garment_unsupported_version",
        ],
        &[],
    ),
    c(
        "physics.cloth_set_budget",
        r#"{ "max_gpu_ms": 2.0, "max_learned_characters": 4 }"#,
        &["F0003", "cloth_bad_param", "cloth_plugin_missing"],
        &[],
    ),
    c(
        "physics.cloth_fabrics",
        r#"{ "edge_length": 0.02 }"#,
        &["cloth_bad_param"],
        &[],
    ),
    c(
        "cloth.tear_get",
        r#"{ "target": { "name": "banner" } }"#,
        &[
            "F0003",
            "cloth_bad_param",
            "cloth_not_found",
            "cloth_plugin_missing",
        ],
        &[],
    ),
    c(
        "cloth.tear_set",
        r#"{ "target": { "name": "banner" }, "remesh": { "enabled": true, "toughness": 1.4, "max_splits_per_step": 4 } }"#,
        &[
            "F0003",
            "cloth_bad_param",
            "cloth_negative",
            "cloth_non_finite",
            "cloth_not_found",
            "cloth_plugin_missing",
        ],
        &[],
    ),
    // GPU breadcrumbs and the trace recorder (spec 54, ADR-2307; book/agents/gpu-breadcrumbs-and-trace.md).
    c(
        "render.breadcrumbs",
        r#"{ "frames": 2, "source": "live" }"#,
        &[
            "F0003",
            "breadcrumbs_off",
            "invalid_value",
            "no_bundle",
            "unknown_field",
        ],
        &[],
    ),
    c(
        "telemetry.mark",
        r#"{ "name": "boss door opened" }"#,
        &[
            "data_too_large",
            "invalid_value",
            "name_too_long",
            "unknown_field",
        ],
        &[],
    ),
    c(
        "telemetry.range_open",
        r#"{ "name": "stress", "lane": "main" }"#,
        &["invalid_lane", "invalid_value", "name_too_long", "unknown_field"],
        &[],
    ),
    c(
        "telemetry.range_close",
        r#"{ "id": 1 }"#,
        &["F0003", "invalid_value", "unknown_field", "unknown_range"],
        &[],
    ),
    c(
        "telemetry.trace",
        r#"{ "action": "start", "file": "boss" }"#,
        &[
            "bad_file_name",
            "invalid_value",
            "trace_busy",
            "trace_io",
            "trace_not_writing",
            "unknown_field",
        ],
        &[],
    ),
    c(
        "telemetry.screenshot_mark",
        r#"{ "name": "door open", "size": [640, 360] }"#,
        &[
            "F0003",
            "invalid_value",
            "name_too_long",
            "no_renderer",
            "screenshot_failed",
            "trace_io",
            "trace_not_writing",
            "unknown_field",
        ],
        &[],
    ),
    c("update.status", r#"{}"#, &["invalid_value", "unknown_field"], &[]),
    c("update.check", r#"{}"#, &["invalid_value", "unknown_field"], &[]),
    c(
        "startup.report",
        r#"{}"#,
        &["invalid_value", "unknown_field"],
        &[],
    ),
    c(
        "handoff.serve",
        r#"{ "path": "bundle.bin", "game_id": "sample.game", "package_id": "org.example.sample", "game_display_name": "Sample", "name": "save.bin", "kind": "save", "kind_version": 1, "rules_id": "rules.sample", "min_game_version": "1" }"#,
        &[
            "handoff_bad_params",
            "handoff_busy",
            "handoff_io",
            "invalid_value",
            "unknown_field",
        ],
        &[],
    ),
    c(
        "handoff.status",
        r#"{}"#,
        &["handoff_io", "invalid_value", "unknown_field"],
        &[],
    ),
    c(
        "handoff.cancel",
        r#"{}"#,
        &[
            "handoff_io",
            "handoff_not_running",
            "invalid_value",
            "unknown_field",
        ],
        &[],
    ),
    c(
        "handoff.receive",
        r#"{ "uri": "regia-companion:1?v=1", "dest_dir": "inbox" }"#,
        &[
            "handoff_bad_params",
            "handoff_busy",
            "handoff_expired",
            "handoff_io",
            "invalid_value",
            "unknown_field",
        ],
        &[],
    ),
];

// Host-side editor contracts: data only, with no runtime dependency on the editor.
// Their schemas and handlers are installed by regia_editor (ADR-7824).
const FRAME_DEBUGGER_CONTRACTS: &[MethodContract] = &[
    c(
        "editor.frame_capture",
        r#"{"action":"start"}"#,
        &[
            "capture_no_play_window",
            "capture_no_session",
            "capture_session_unreachable",
            "capture_unknown_pass",
            "frame_capture_action",
            "frame_capture_budget",
            "frame_draw_identity",
        ],
        &[],
    ),
    heavy(
        "editor.frame_pass",
        r#"{"index":0}"#,
        &["frame_capture_missing", "frame_image_encode", "frame_pass_index"],
        &[],
    ),
    // Draw records of a capture (ADR-8224, ADR-11559).
    c(
        "editor.frame_draw",
        r#"{"index":0}"#,
        &["frame_capture_missing", "frame_draw_identity", "frame_draw_index"],
        &[],
    ),
];

/// Contracts for review methods supplied by the desktop editor (ADR-7841).
/// Their handlers and schema rows stay in the editor crate.
pub const REVIEW_EDITOR_CONTRACTS: &[MethodContract] = &[
    c(
        "editor.note_add",
        r#"{"text":"Check clearance","position":[0,0,0]}"#,
        &[
            "note_edit",
            "note_entity",
            "note_level",
            "note_placement",
            "note_text",
        ],
        &[
            Limit::Bytes {
                param: "text",
                max: 16384,
            },
            Limit::Items {
                param: "position",
                max: 3,
            },
        ],
    ),
    c(
        "editor.note_reply",
        r#"{"entity":4294967310,"text":"Adjusted"}"#,
        &[
            "note_edit",
            "note_entity",
            "note_not_found",
            "note_text",
            "note_thread_full",
        ],
        &[Limit::Bytes {
            param: "text",
            max: 16384,
        }],
    ),
    c(
        "editor.note_resolve",
        r#"{"entity":4294967310,"resolved":true}"#,
        &["note_edit", "note_entity", "note_not_found", "note_resolved"],
        &[],
    ),
    c("editor.note_list", r#"{"filter":"open"}"#, &["note_filter"], &[]),
    c(
        "editor.activity",
        r#"{"since":0,"source":"all","method":""}"#,
        &["activity_filter"],
        &[],
    ),
    c(
        "editor.seat_client",
        r#"{"session":1,"action":"disconnect"}"#,
        &["session_not_found", "session_bad_action", "session_owner_only"],
        &[],
    ),
    c("editor.save", r#"{}"#, &["seat_staging_unsupported"], &[]),
];

/// Contract of the editor-only hosted session method (registered by regia_editor).
pub const HOSTED_AGENT_CONTRACT: MethodContract = c(
    "editor.agent_sessions",
    r#"{"action":"list"}"#,
    &[
        "seat_staging_unsupported",
        "session_bad_action",
        "session_bad_commands",
        "session_bad_message",
        "session_bad_mode",
        "session_bad_plan",
        "session_bad_staged",
        "session_busy",
        "session_credentials",
        "session_io",
        "session_limit",
        "session_no_project",
        "session_not_configured",
        "session_not_found",
        "session_owner_only",
        "session_plan_pending",
        "session_preview_no_viewport",
        "session_preview_too_large",
        "session_propose_live_unsupported",
        "session_spawn",
        "session_staged_busy",
        "session_staged_failed",
        "session_staged_full",
        "session_staged_invalid",
        "session_stopped",
        "session_bad_usage",
        "session_budget_reached",
    ],
    &[
        Limit::Bytes {
            param: "text",
            max: 8192,
        },
        // P-369 (ADR-8375): at most 32 calls are ever staged in one session.
        Limit::Items {
            param: "items",
            max: 32,
        },
    ],
);

/// Contracts of the tool-side `release.*` methods (ADR-8557, ADR-8687, ADR-8846, ADR-16774,
/// ADR-16852). Their schemas and handlers are installed by the editor (`regia_editor`'s `release_agent`), because they read
/// release directories through the pipeline crate `regia_release_chunks`, which a runtime crate
/// must not link (ADR-10356). Data only, like the other host tables: the runtime neither links
/// the editor nor the pipeline. The editor test `release_contracts_match_the_schemas` keeps the
/// rows equal to what it registers; the codes are documented on
/// `book/agents/release-verify-diff.md`, `release-sign.md`, `release-evidence.md` and
/// `engine-update.md`.
pub const RELEASE_HOST_CONTRACTS: &[MethodContract] = &[
    c("release.verify", r#"{ "dir": "release" }"#, &["release_dir"], &[]),
    c(
        "release.diff",
        r#"{ "old": "old", "new": "new" }"#,
        &["release_input"],
        &[],
    ),
    c(
        "release.sign_status",
        r#"{ "dir": "release" }"#,
        &["release_dir"],
        &[],
    ),
    c(
        "release.upload_dry_run",
        r#"{ "dir": "release", "config": "host.toml" }"#,
        &["release_dir"],
        &[],
    ),
    c(
        "release.evidence",
        r#"{ "dir": "release", "scenarios": "release-scenarios.toml" }"#,
        &[
            "evidence_catalog_invalid",
            "evidence_no_catalog",
            "evidence_no_listing",
            "release_dir",
            "release_manifests_disagree",
        ],
        &[],
    ),
    c(
        "release.published_check",
        r#"{ "dir": "release", "trust_keys": ["RWQ..."] }"#,
        &[
            "bad_key",
            "bad_signature",
            "bad_signature_file",
            "bad_sums",
            "io",
            "name_not_digest",
            "no_pinned_key",
            "release_dir",
            "too_many_keys",
            "wrong_signer",
        ],
        &[],
    ),
];

/// Looks a method's contract up by its JSON-RPC name ([`CONTRACTS`], then
/// [`EXTENSION_CONTRACTS`], then [`WORLD_TOOL_HOST_CONTRACTS`], the editor history, frame debugger and
/// review host contracts, [`REVIEW_EDITOR_CONTRACTS`], [`PROJECT_BRIEF_HOST_CONTRACTS`], then
/// [`RELEASE_HOST_CONTRACTS`]).
pub fn contract(method: &str) -> Option<&'static MethodContract> {
    if method == "agent.panel" {
        return Some(&HOSTED_PANEL_CONTRACT);
    }
    if method == "asset.drop_coincident" {
        return Some(&GEOMETRY_FIX_HOST_CONTRACT);
    }
    if method == "editor.agent_sessions" {
        return Some(&HOSTED_AGENT_CONTRACT);
    }
    if method == "cli.commands" {
        return Some(&CLI_HOST_CONTRACT);
    }
    CONTRACTS
        .iter()
        .chain(EXTENSION_CONTRACTS)
        .chain(WORLD_TOOL_HOST_CONTRACTS)
        .chain(EDITOR_HISTORY_CONTRACTS)
        .chain(PROJECT_SAVE_CONTRACTS)
        .chain(FRAME_DEBUGGER_CONTRACTS)
        .chain(REVIEW_EDITOR_CONTRACTS)
        .chain(EDITOR_COLLAB_CONTRACTS)
        .chain(PROJECT_BRIEF_HOST_CONTRACTS)
        .chain(RELEASE_HOST_CONTRACTS)
        .find(|c| c.method == method)
}

/// Editor world-tool contracts. Names and limits only: the runtime never links the editor.
pub const WORLD_TOOL_HOST_CONTRACTS: &[MethodContract] = &[
    heavy(
        "editor.terrain_region",
        r#"{"op":"copy","rect":[0,0,16,16]}"#,
        &["terrain_region_invalid"],
        &[items("rect", 4), items("at", 2), bytes("path", 4096)],
    ),
    heavy(
        "editor.terrain_mask",
        r#"{"op":"paint","center":[0.0,0.0],"radius":8.0,"strength":1.0}"#,
        &[
            "terrain_mask_no_terrain",
            "terrain_mask_bad_op",
            "terrain_mask_bad_params",
            "terrain_mask_stroke_active",
        ],
        &[
            items("center", 2),
            items("to", 2),
            items("path", 4096),
            items("rect", 4),
            range("radius", 0.01, 4096.0),
            range("hardness", 0.0, 1.0),
            range("strength", 0.0, 1.0),
            range("value", 0.0, 1.0),
        ],
    ),
    heavy(
        "editor.terrain_spline",
        r#"{"op":"attach","entity":4294967296,"points":[[-8.0,0.0,0.0],[8.0,0.0,0.0]],"width":6.0,"falloff":4.0}"#,
        &["terrain_spline_invalid"],
        &[
            items("points", 4096),
            items("position", 3),
            range("width", 0.0, 1000.0),
            range("falloff", 0.0, 1000.0),
            range("layer", -1.0, 65535.0),
            range("strength", 0.0, 1.0),
            range("spacing", 0.5, 1000.0),
            range("offset", -1000.0, 1000.0),
            bytes("prefab", 64),
        ],
    ),
    heavy(
        "editor.kit_paint",
        r#"{"folder":"assets/kit","piece":"assets/kit/wall.gltf","cells":[[0,0],[1,0]],"floor":0,"rotation":0}"#,
        &["kit_paint_invalid"],
        &[
            items("cells", 4096),
            range("cells", -1000000.0, 1000000.0),
            range("floor", -1000000.0, 1000000.0),
            range("grid", 0.01, 10000.0),
            bytes("folder", 4096),
            bytes("piece", 4096),
        ],
    ),
    // The DSP graph's offline audition (spec 130 § 7, ADR-10787): renders up to 10 s of audio.
    heavy(
        "editor.dsp_audition",
        r#"{"frames":48000,"probe":"sine_440","bus":"Master","taps":["Master"]}"#,
        &[
            "dsp_audition_mixer_down",
            "dsp_bad_name",
            "dsp_bad_probe",
            "dsp_bad_value",
            "dsp_curve_not_sorted",
            "dsp_graph_newer_format",
            "dsp_graph_parse_failed",
            "dsp_io_failed",
            "dsp_param_not_live",
            "dsp_too_many_modulations",
            "dsp_too_many_modulators",
            "dsp_unknown_bus",
            "dsp_unknown_modulator",
            "dsp_unknown_param",
            "dsp_unknown_patch",
            "dsp_unknown_send",
        ],
        &[
            items("taps", 33),
            bytes("graph", 1 << 20),
            bytes("probe", 4096),
            bytes("bus", 4096),
        ],
    ),
    heavy(
        "editor.surface_snap_stroke",
        r#"{"points":[[280,240],[320,240],[360,240]],"view":"front"}"#,
        &[
            "surface_snap_no_entity",
            "surface_snap_no_transform",
            "surface_snap_bad_parent",
        ],
        &[items("points", 4096)],
    ),
    heavy(
        "editor.placement_settle",
        r#"{"entities":[4294967301],"max_steps":1200,"rest_speed":0.02}"#,
        &[
            "placement_no_entities",
            "placement_no_collider",
            "placement_not_settled",
        ],
        &[
            items("entities", 4096),
            range("max_steps", 1.0, 6000.0),
            range("rest_speed", 0.0, 10.0),
        ],
    ),
    heavy(
        "editor.placement_separate",
        r#"{"entities":[4294967301,4294967302]}"#,
        &["placement_no_entities", "placement_no_collider"],
        &[items("entities", 4096)],
    ),
    heavy(
        "editor.cloth_paint_stroke",
        r#"{"points":[[0,-0.1,0],[0.2,-0.1,0]],"pressures":[0,1],"radius":0.05}"#,
        &[
            "cloth_panel_no_doc",
            "cloth_panel_no_sim_mesh",
            "cloth_panel_bad_value",
            "cloth_bad_param",
            "cloth_particle_out_of_range",
        ],
        &[
            items("pixels", 4096),
            items("pressures", 4096),
            range("pressures", 0.0, 1.0),
        ],
    ),
    heavy(
        "editor.mesh_paint_stroke",
        r#"{"pixels":[[300,240],[340,240]],"view":"front","color":[1,0,0],"channels":"r","radius":0.5}"#,
        &[
            "mesh_paint_no_entity",
            "mesh_paint_no_mesh",
            "mesh_paint_bad_settings",
            "mesh_paint_bad_stroke",
            "mesh_paint_newer_version",
        ],
        &[
            items("pixels", 4096),
            items("points", 4096),
            items("pressures", 4096),
            range("pressures", 0.0, 1.0),
            range("strength", 0.0, 1.0),
            range("flow", 0.0, 1.0),
        ],
    ),
    c(
        "editor.mesh_paint_state",
        r#"{"vertices":[0,1,2]}"#,
        &["mesh_paint_no_entity"],
        &[items("vertices", 256)],
    ),
    c(
        "editor.mesh_paint_clear",
        "{}",
        &["mesh_paint_no_entity", "mesh_paint_none"],
        &[],
    ),
    heavy(
        "editor.model_remesh_uniform",
        r#"{ "options": {} }"#,
        &[
            "gen_invalid_input",
            "gen_too_large",
            "geometry_attributes_locked",
            "geometry_busy",
            "geometry_invalid_params",
            "geometry_stale_document",
            "job_start_failed",
            "model_no_document",
        ],
        &[],
    ),
    heavy(
        "editor.model_remesh_adaptive",
        r#"{ "options": {} }"#,
        &[
            "gen_invalid_input",
            "gen_too_large",
            "geometry_attributes_locked",
            "geometry_busy",
            "geometry_invalid_params",
            "geometry_stale_document",
            "job_start_failed",
            "model_no_document",
        ],
        &[],
    ),
    heavy(
        "editor.model_fair",
        r#"{ "options": {} }"#,
        &[
            "gen_invalid_input",
            "gen_too_large",
            "geometry_attributes_locked",
            "geometry_busy",
            "geometry_invalid_params",
            "geometry_stale_document",
            "job_start_failed",
            "model_no_document",
        ],
        &[],
    ),
    heavy(
        "editor.model_fill_holes",
        r#"{ "options": {} }"#,
        &[
            "gen_invalid_input",
            "gen_too_large",
            "geometry_attributes_locked",
            "geometry_busy",
            "geometry_invalid_params",
            "geometry_stale_document",
            "job_start_failed",
            "model_no_document",
        ],
        &[],
    ),
    heavy(
        "editor.model_curvature",
        r#"{ "options": {} }"#,
        &[
            "gen_invalid_input",
            "gen_too_large",
            "geometry_attributes_locked",
            "geometry_busy",
            "geometry_invalid_params",
            "geometry_stale_document",
            "job_start_failed",
            "model_no_document",
        ],
        &[],
    ),
    heavy(
        "editor.model_geodesic",
        r#"{ "options": { "sources": [0] } }"#,
        &[
            "gen_invalid_input",
            "gen_too_large",
            "geometry_attributes_locked",
            "geometry_busy",
            "geometry_invalid_params",
            "geometry_stale_document",
            "job_start_failed",
            "model_no_document",
        ],
        &[],
    ),
    heavy(
        "editor.model_decimate",
        r#"{ "options": {} }"#,
        &[
            "gen_invalid_input",
            "gen_too_large",
            "geometry_attributes_locked",
            "geometry_busy",
            "geometry_invalid_params",
            "geometry_stale_document",
            "job_start_failed",
            "model_no_document",
        ],
        &[],
    ),
    heavy(
        "editor.mesh_paint_bake_source",
        "{}",
        &[
            "mesh_paint_no_entity",
            "mesh_paint_no_paint",
            "mesh_paint_newer_version",
            "mesh_paint_source_not_gltf",
            "mesh_paint_source_unsupported",
            "mesh_paint_stale",
            "mesh_paint_shared_primitive",
            "mesh_paint_write_failed",
            "path_outside_project",
        ],
        &[],
    ),
    heavy(
        "editor.mesh_paint_texture",
        r#"{"points":[[0.25,0.25,0]],"direction":[0,0,-1],"color":[1,0,0],"radius":0.2}"#,
        &[
            "mesh_paint_no_entity",
            "mesh_paint_no_mesh",
            "mesh_paint_bad_settings",
            "mesh_paint_bad_stroke",
            "mesh_paint_no_texture",
            "mesh_paint_texture_unsupported",
            "mesh_paint_write_failed",
            "path_outside_project",
        ],
        &[
            items("pixels", 4096),
            items("points", 4096),
            items("pressures", 4096),
            range("pressures", 0.0, 1.0),
            range("strength", 0.0, 1.0),
            range("flow", 0.0, 1.0),
        ],
    ),
];

/// Test helper: panics unless `method`'s contract lists `code`. A handler test that proves a call
/// answers with `code` calls this too, so a code the handler emits cannot be missing from the
/// contract `agent.schema` publishes.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn assert_listed(method: &str, code: &str) {
    let Some(found) = contract(method) else {
        // invariant: test helper (feature `test-support`), never in a shipped build.
        panic!("{method} has no contract");
    };
    assert!(
        found.errors.contains(&code) || UNIVERSAL_ERRORS.contains(&code),
        "{method} answers with `{code}`, but its contract lists only {:?}",
        found.errors
    );
}

/// Test helper: panics unless every key of `answer` is named in `method`'s schema `result`
/// description. Keys are checked at the top level and inside the objects of a field the
/// description shapes itself (`name: {` or `name: [{`); other nested values are opaque.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn assert_result_named(method: &str, answer: &Value) {
    fn named(text: &str, key: &str) -> bool {
        let ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
        text.match_indices(key).any(|(at, _)| {
            !text[..at].chars().next_back().is_some_and(ident)
                && !text[at + key.len()..].chars().next().is_some_and(ident)
        })
    }
    fn walk(text: &str, value: &Value, path: &str, missing: &mut Vec<String>) {
        let Value::Object(map) = value else {
            return;
        };
        for (key, inner) in map {
            if !named(text, key) {
                missing.push(format!("{path}{key}"));
            }
            if text.contains(&format!("{key}: {{")) {
                walk(text, inner, &format!("{path}{key}."), missing);
            }
            if text.contains(&format!("{key}: [{{"))
                && let Some(first) = inner.as_array().and_then(|items| items.first())
            {
                walk(text, first, &format!("{path}{key}[0]."), missing);
            }
        }
    }
    let Some(schema) = crate::schema::method(method) else {
        // invariant: test helper (feature `test-support`), never in a shipped build.
        panic!("{method} is not a schema method");
    };
    let mut missing = Vec::new();
    walk(schema.result, answer, "", &mut missing);
    assert!(
        missing.is_empty(),
        "{method} answers with {missing:?}, which its schema result does not name: {}",
        schema.result
    );
}

/// The dispatcher's parameter gate: `params` is an object or absent, and every limit holds.
/// Host methods without a registered contract receive the default caps only.
#[doc(hidden)]
pub fn check_params(contract: Option<&MethodContract>, params: &Value) -> Result<(), RpcError> {
    let object = match params {
        Value::Null => return Ok(()),
        Value::Object(object) => object,
        other => {
            return Err(limit_error(
                format!("`params` must be a JSON object, not {}", json_type(other)),
                "params",
                "wrong_param_type",
                None,
            ));
        }
    };
    let limits = contract.map_or(&[][..], |c| c.limits);
    for limit in limits {
        if let Some(why) = object.get(limit.param()).and_then(|value| limit.violation(value)) {
            return Err(limit_error(why, limit.param(), "param_limit", Some(limit)));
        }
    }
    for (name, value) in object {
        let has = |items: bool| {
            limits.iter().any(|limit| {
                limit.param() == name.as_str()
                    && matches!(
                        (limit, items),
                        (Limit::Items { .. }, true) | (Limit::Bytes { .. }, false)
                    )
            })
        };
        match value {
            Value::Array(list) if list.len() > DEFAULT_MAX_ITEMS && !has(true) => {
                return Err(limit_error(
                    format!("`{name}` holds {} items; at most {DEFAULT_MAX_ITEMS}", list.len()),
                    name,
                    "param_limit",
                    None,
                ));
            }
            Value::String(text) if text.len() > DEFAULT_MAX_BYTES && !has(false) => {
                return Err(limit_error(
                    format!("`{name}` is {} bytes; at most {DEFAULT_MAX_BYTES}", text.len()),
                    name,
                    "param_limit",
                    None,
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

/// `invalid_params` for parameter `param`, under a stable code of its own.
fn limit_error(message: String, param: &str, error_code: &str, limit: Option<&Limit>) -> RpcError {
    let mut data = json!({
        "code": "F0002",
        "error_code": error_code,
        "param": param,
        "hint": "agent.schema lists each method's params and limits",
    });
    if let (Some(limit), Some(map)) = (limit, data.as_object_mut()) {
        map.insert("limit".into(), limit.to_json());
    }
    RpcError {
        code: protocol::INVALID_PARAMS,
        message,
        data: Some(data),
    }
}

fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// Whether `code` has the shape of a protocol error code: `F` and four digits, or lowercase
/// ASCII letters, digits and `_` starting with a letter.
pub fn is_error_code(code: &str) -> bool {
    let bytes = code.as_bytes();
    let f_code = bytes.len() == 5 && bytes[0] == b'F' && bytes[1..].iter().all(u8::is_ascii_digit);
    let snake = bytes.first().is_some_and(u8::is_ascii_lowercase)
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_');
    f_code || snake
}

/// Guarded-save contracts published by an editor host that registered the corresponding schemas.
const PROJECT_SAVE_CONTRACTS: &[MethodContract] = &[
    heavy(
        "editor.save_project_as",
        r#"{"dest":"/tmp/regia-project-copy"}"#,
        &["path_outside_project", "project_read_only", "project_save_failed"],
        &[],
    ),
    c("editor.project_lock", "{}", &["F0003"], &[]),
    c("editor.write_health", "{}", &[], &[]),
    c(
        "editor.save_level",
        r#"{"path":"assets/map.level.ron"}"#,
        &[
            "F0003",
            "locked_by_other",
            "project_read_only",
            "project_revision_conflict",
            "project_save_failed",
        ],
        &[],
    ),
    c(
        "editor.save_all",
        "{}",
        &[
            "project_read_only",
            "project_revision_conflict",
            "project_save_failed",
        ],
        &[],
    ),
];

/// Contracts for the editor host's shared-history and recovery methods.
/// These are published only when the host registers the matching schemas.
pub const EDITOR_HISTORY_CONTRACTS: &[MethodContract] = &[
    c("editor.history", "{}", &[], &[]),
    c(
        "editor.undo_to",
        r#"{"entry":1}"#,
        &["F0003", "transaction_active", "transaction_owner"],
        &[],
    ),
    c(
        "editor.history_jump",
        r#"{"index":0}"#,
        &["history_index", "transaction_active", "transaction_owner"],
        &[],
    ),
    c(
        "editor.transaction_begin",
        r#"{"label":"Arrange scene"}"#,
        &["transaction_nested", "transaction_owner"],
        &[Limit::Bytes {
            param: "label",
            max: 1024,
        }],
    ),
    c(
        "editor.transaction_commit",
        "{}",
        &["transaction_missing", "transaction_owner"],
        &[],
    ),
    c(
        "editor.transaction_abort",
        "{}",
        &["transaction_missing", "transaction_owner"],
        &[],
    ),
    c("editor.gpu_recovery", "{}", &[], &[]),
    c(
        "editor.gpu_loss_test",
        r#"{"kind":"loss"}"#,
        &["gpu_loss_kind_unknown", "editor_headless"],
        &[],
    ),
    c("editor.safe_mode_state", "{}", &[], &[]),
    c("editor.window_state", "{}", &[], &[]),
    c(
        "editor.reopen_session",
        r#"{"choice":"skip"}"#,
        &[
            "session_restore_dirty",
            "session_restore_safe_mode",
            "session_restore_unavailable",
        ],
        &[],
    ),
    c(
        "editor.safe_mode_restart",
        "{}",
        &["safe_mode_inactive", "transaction_owner"],
        &[],
    ),
];

// Editor-host metadata only (ADR-7842): no editor dependency or runtime handler registration.
const EDITOR_COLLAB_CONTRACTS: &[MethodContract] = &[
    c(
        "editor.collab_host",
        r#"{ "action": "start", "address": "127.0.0.1:48100", "name": "Avery" }"#,
        &[
            "collab_bad_address",
            "collab_bad_params",
            "collab_busy",
            "collab_full",
            "collab_io",
            "collab_not_host",
            "collab_not_pending",
        ],
        &[bytes("name", 64), bytes("address", 128)],
    ),
    c(
        "editor.collab_join",
        r#"{ "address": "127.0.0.1:48100", "name": "Morgan" }"#,
        &[
            "collab_bad_address",
            "collab_bad_params",
            "collab_busy",
            "collab_io",
        ],
        &[bytes("name", 64), bytes("address", 128)],
    ),
    c("editor.collab_leave", r#"{}"#, &["collab_bad_params"], &[]),
    c("editor.collab_participants", r#"{}"#, &["collab_bad_params"], &[]),
    c(
        "editor.collab_jump",
        r#"{ "participant": 2 }"#,
        &["collab_bad_params", "collab_unknown_participant"],
        &[],
    ),
    c(
        "editor.collab_edit_scope",
        r#"{ "participant": 2, "capabilities": ["observe", "edit"] }"#,
        &[
            "collab_bad_params",
            "collab_no_edit_channel",
            "collab_not_host",
            "collab_unknown_participant",
        ],
        &[],
    ),
    c(
        "editor.collab_lock",
        r#"{ "action": "acquire", "entities": ["00000000-0000-0000-0000-000000000042"] }"#,
        &[
            "collab_bad_params",
            "collab_locked",
            "collab_no_edit_channel",
            "collab_not_held",
            "collab_target_gone",
            "collab_too_many_locks",
            "collab_too_many_targets",
        ],
        &[],
    ),
    c(
        "editor.collab_locks",
        r#"{}"#,
        &["collab_bad_params", "collab_no_edit_channel"],
        &[],
    ),
    c(
        "editor.collab_log",
        r#"{ "from": 1, "count": 64 }"#,
        &["collab_bad_params", "collab_no_edit_channel"],
        &[],
    ),
    c(
        "editor.collab_resync",
        r#"{}"#,
        &["collab_bad_params", "collab_no_edit_channel"],
        &[],
    ),
    c(
        "editor.collab_export_log",
        r#"{ "enabled": true }"#,
        &[
            "collab_bad_params",
            "collab_export_off",
            "collab_io",
            "collab_no_edit_channel",
            "collab_no_project",
            "collab_not_host",
        ],
        &[],
    ),
    c(
        "editor.collab_archive",
        r#"{ "action": "open", "epoch": 1 }"#,
        &[
            "collab_archive_closed",
            "collab_archive_invalid",
            "collab_archive_missing",
            "collab_archive_too_large",
            "collab_bad_params",
            "collab_io",
            "collab_no_project",
        ],
        &[],
    ),
    c(
        "editor.collab_assets",
        r#"{ "action": "status" }"#,
        &[
            "collab_asset_bad_params",
            "collab_asset_corrupt",
            "collab_asset_locked",
            "collab_asset_manifest_full",
            "collab_asset_not_claimed",
            "collab_asset_out_of_root",
            "collab_asset_stale",
            "collab_asset_too_large",
            "collab_bad_params",
            "collab_io",
            "collab_no_edit_channel",
            "collab_no_project",
            "collab_scope",
            "collab_too_many_locks",
        ],
        &[],
    ),
];

/// Alias contract for the hosted panel's `agent.panel` surface.
pub const HOSTED_PANEL_CONTRACT: MethodContract = MethodContract {
    method: "agent.panel",
    ..HOSTED_AGENT_CONTRACT
};

/// `editor.brief_open` lives in the editor. `brief_too_large` is not a runtime `project.brief` error.
pub const PROJECT_BRIEF_HOST_CONTRACTS: &[MethodContract] = &[c(
    "editor.brief_open",
    r#"{}"#,
    &["brief_too_large", "brief_unreadable"],
    &[],
)];

/// The command-line reference the editor registers (`regia_editor`'s `cli_agent`, ADR-16920). The runtime does
/// not link the reference data; the editor test `the_cli_contract_matches_the_schema` keeps the two equal.
pub const CLI_HOST_CONTRACT: MethodContract = c(
    "cli.commands",
    r#"{ "command": "package" }"#,
    &["cli_command_unknown"],
    &[bytes("command", 256)],
);

/// Editor-owned source repair's heavy request class and bounded path parameters (ADR-12145).
/// Its implementation stays in regia_editor; runtime crates have no asset-pipeline dependency.
pub const GEOMETRY_FIX_HOST_CONTRACT: MethodContract = heavy(
    "asset.drop_coincident",
    r#"{ "path":"assets/model.glb" }"#,
    &["F0003"],
    &[bytes("path", 4096), bytes("output", 4096)],
);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::METHODS;

    /// Whether `value` has the schema kind `kind` (`"number"`, `"integer"`, `"string"`, ...).
    fn has_kind(value: &Value, kind: &str) -> bool {
        match kind {
            "number" => value.is_number(),
            "integer" => value.is_i64() || value.is_u64(),
            "string" => value.is_string(),
            "boolean" => value.is_boolean(),
            "array" => value.is_array(),
            "object" => value.is_object(),
            _ => true,
        }
    }

    #[test]
    fn every_schema_method_has_exactly_one_contract() {
        let mut methods: Vec<&str> = METHODS.iter().map(|m| m.name).collect();
        methods.sort_unstable();
        let mut contracts: Vec<&str> = CONTRACTS.iter().map(|c| c.method).collect();
        contracts.sort_unstable();
        let before = contracts.len();
        contracts.dedup();
        assert_eq!(contracts.len(), before, "one contract per method");
        assert_eq!(
            contracts, methods,
            "CONTRACTS and schema::METHODS name the same methods"
        );
    }

    #[test]
    fn examples_match_the_schema() {
        let mut problems = Vec::new();
        for contract in CONTRACTS {
            let Some(schema) = crate::schema::method(contract.method) else {
                continue;
            };
            let example = match serde_json::from_str::<Value>(contract.example) {
                Ok(Value::Object(object)) => object,
                Ok(other) => {
                    problems.push(format!(
                        "{}: example is {}, not an object",
                        contract.method,
                        json_type(&other)
                    ));
                    continue;
                }
                Err(error) => {
                    problems.push(format!("{}: example is not JSON: {error}", contract.method));
                    continue;
                }
            };
            for (name, value) in &example {
                match schema.params.iter().find(|p| p.name == name.as_str()) {
                    None => problems.push(format!("{}: example names undeclared `{name}`", contract.method)),
                    Some(param) if !has_kind(value, param.kind) => problems.push(format!(
                        "{}: example `{name}` is {}, schema says {}",
                        contract.method,
                        json_type(value),
                        param.kind
                    )),
                    Some(_) => {}
                }
            }
            for param in schema.params.iter().filter(|p| p.required) {
                if !example.contains_key(param.name) {
                    problems.push(format!(
                        "{}: example lacks required `{}`",
                        contract.method, param.name
                    ));
                }
            }
            if let Err(error) = check_params(Some(contract), &Value::Object(example)) {
                problems.push(format!(
                    "{}: example breaks a limit: {}",
                    contract.method, error.message
                ));
            }
        }
        assert!(problems.is_empty(), "contract examples:\n{}", problems.join("\n"));
    }

    /// `render.sample_baked_gi` publishes a point object the handler accepts, and `F0003`
    /// for a missing renderer or volume. `level.sample_baked_gi` keeps the bare array.
    #[test]
    fn render_sample_baked_gi_example_is_a_point_object_and_lists_not_found() {
        let render = contract("render.sample_baked_gi").expect("contract");
        assert!(render.errors.contains(&"F0003"), "{:?}", render.errors);
        let example = render.example_json();
        let points = example["points"].as_array().expect("points");
        assert!(
            points
                .iter()
                .all(|point| point.get("p").and_then(Value::as_array).is_some()),
            "{points:?}"
        );
        let level = contract("level.sample_baked_gi").expect("level contract");
        let level_example = level.example_json();
        let bare = level_example["points"][0].as_array().expect("bare array");
        assert_eq!(bare.len(), 3);
    }

    #[test]
    fn errors_are_known_sorted_codes() {
        let mut problems = Vec::new();
        for contract in CONTRACTS {
            let mut sorted = contract.errors.to_vec();
            sorted.sort_unstable();
            sorted.dedup();
            if sorted != contract.errors {
                problems.push(format!("{}: errors are not sorted and unique", contract.method));
            }
            for code in contract.errors {
                if !is_error_code(code) {
                    problems.push(format!(
                        "{}: `{code}` is not a protocol error code",
                        contract.method
                    ));
                }
                if UNIVERSAL_ERRORS.contains(code) {
                    problems.push(format!(
                        "{}: `{code}` is universal; do not list it",
                        contract.method
                    ));
                }
                if crate::error_codes::lookup(code).is_none() {
                    problems.push(format!(
                        "{}: errors.explain does not know `{code}`",
                        contract.method
                    ));
                }
            }
        }
        assert!(problems.is_empty(), "contract errors:\n{}", problems.join("\n"));
    }

    #[test]
    fn limits_name_declared_params_of_the_right_kind() {
        let mut problems = Vec::new();
        for contract in CONTRACTS {
            let Some(schema) = crate::schema::method(contract.method) else {
                continue;
            };
            for limit in contract.limits {
                let Some(param) = schema.params.iter().find(|p| p.name == limit.param()) else {
                    problems.push(format!(
                        "{}: limit on undeclared `{}`",
                        contract.method,
                        limit.param()
                    ));
                    continue;
                };
                let fits = match limit {
                    Limit::Range { min, max, .. } => {
                        min <= max && matches!(param.kind, "number" | "integer" | "array" | "any")
                    }
                    Limit::Items { max, .. } => *max > 0 && matches!(param.kind, "array" | "any"),
                    Limit::Bytes { max, .. } => *max > 0 && matches!(param.kind, "string" | "any"),
                };
                if !fits {
                    problems.push(format!(
                        "{}: {} does not fit a {} param",
                        contract.method,
                        limit.describe(),
                        param.kind
                    ));
                }
            }
        }
        assert!(problems.is_empty(), "contract limits:\n{}", problems.join("\n"));
    }

    #[test]
    fn multi_frame_and_whole_world_calls_are_heavy() {
        // The class only adds a budget on top of the mutating one. Multi-frame captures and
        // whole-world walks must be heavy so a loop of them cannot stall the frame.
        for name in [
            "seeing.capture_sequence",
            "seeing.contact_sheet",
            "scene.serialize",
            "package.parity",
            "physics.v2_vehicle_simulate",
            "physics.v2_walker_gait_simulate",
        ] {
            assert_eq!(contract(name).map(|c| c.cost), Some(Cost::Heavy), "{name}");
        }
    }

    #[test]
    fn check_params_refuses_non_objects_and_oversized_values() {
        assert!(check_params(None, &Value::Null).is_ok());
        assert!(check_params(None, &json!({})).is_ok());
        for bad in [json!([1]), json!("x"), json!(5), json!(true)] {
            let error = check_params(None, &bad).expect_err("non-object params");
            assert_eq!(error.code, protocol::INVALID_PARAMS, "{bad}");
        }
        let long = "x".repeat(DEFAULT_MAX_BYTES + 1);
        assert!(check_params(None, &json!({ "text": long })).is_err());
        assert!(check_params(None, &json!({ "text": "x".repeat(DEFAULT_MAX_BYTES) })).is_ok());
        let many = vec![Value::Null; DEFAULT_MAX_ITEMS + 1];
        assert!(check_params(None, &json!({ "list": many })).is_err());
        assert!(check_params(None, &json!({ "list": vec![Value::Null; DEFAULT_MAX_ITEMS] })).is_ok());
    }

    #[test]
    fn pacing_simulate_cap_fps_matches_the_runner() {
        let pacing = contract("pacing.simulate").expect("contract");
        let accepted = json!({ "refresh_hz": 60, "frame_ms": 2, "frames": 120, "cap_fps": 2000 });
        assert!(
            check_params(Some(pacing), &accepted).is_ok(),
            "2000 is inside 1..=10000"
        );
        let over = json!({ "refresh_hz": 60, "frame_ms": 2, "frames": 120, "cap_fps": 10001 });
        let err = check_params(Some(pacing), &over).expect_err("above the runner max");
        assert_eq!(
            err.data
                .as_ref()
                .and_then(|data| data.get("code"))
                .and_then(|code| code.as_str()),
            Some("F0002")
        );
        assert!(err.message.contains("10000"), "{err:?}");
    }

    #[test]
    fn world_pick_max_distance_zero_is_outside_the_published_range() {
        let pick = contract("world.pick").expect("contract");
        let zero = json!({ "origin": [0.0, 50.0, 0.0], "direction": [0.0, -1.0, 0.0], "max_distance": 0 });
        let err = check_params(Some(pick), &zero).expect_err("0 is not a length");
        assert_eq!(
            err.data
                .as_ref()
                .and_then(|data| data.get("code"))
                .and_then(|code| code.as_str()),
            Some("F0002")
        );
        let tiny = json!({ "origin": [0.0, 50.0, 0.0], "direction": [0.0, -1.0, 0.0], "max_distance": 1e-6 });
        assert!(check_params(Some(pick), &tiny).is_ok());
    }

    #[test]
    fn a_contract_limit_replaces_the_default_cap_and_reports_itself() {
        const WIDE: MethodContract = c(
            "test.wide",
            "{}",
            &[],
            &[
                items("list", DEFAULT_MAX_ITEMS * 2),
                range("n", 1.0, 10.0),
                bytes("s", 4),
            ],
        );
        let many = vec![Value::Null; DEFAULT_MAX_ITEMS + 1];
        assert!(check_params(Some(&WIDE), &json!({ "list": many })).is_ok());
        assert!(check_params(Some(&WIDE), &json!({ "n": 10 })).is_ok());
        assert!(
            check_params(Some(&WIDE), &json!({ "n": "not a number" })).is_ok(),
            "type errors are the handler's"
        );
        assert!(check_params(Some(&WIDE), &json!({ "n": [[1, 2], [3, 10]] })).is_ok());
        let nested = check_params(Some(&WIDE), &json!({ "n": [[1, 2], [3, 11]] }))
            .expect_err("a nested number is out");
        assert_eq!(nested.data.unwrap_or_default()["limit"]["param"], "n");
        for (params, param) in [
            (json!({ "n": 0 }), "n"),
            (json!({ "n": 10.5 }), "n"),
            (json!({ "n": u64::MAX }), "n"),
            (json!({ "s": "hello" }), "s"),
        ] {
            let error = check_params(Some(&WIDE), &params).expect_err("over the limit");
            assert_eq!(error.code, protocol::INVALID_PARAMS);
            let data = error.data.unwrap_or_default();
            assert_eq!(data["code"], "F0002");
            assert_eq!(data["limit"]["param"], param, "{params}");
        }
    }

    #[test]
    fn error_code_shapes() {
        for good in ["F0002", "F0019", "unknown_entity", "ui_bad_flag", "a1"] {
            assert!(is_error_code(good), "{good}");
        }
        for bad in ["", "F002", "F00021", "Unknown", "bad-code", "_x", "1x", "é"] {
            assert!(!is_error_code(bad), "{bad}");
        }
    }

    /// ADR-10356: the tool-side `release.*` contracts are host data. The runtime neither links
    /// the editor nor the pipeline crate, so the rows are checked here against what the runtime
    /// does know: the code shapes, `errors.explain`, and that each method left the runtime schema
    /// and the built-in extension table.
    #[test]
    fn release_host_contracts_are_well_formed_and_outside_the_runtime_surface() {
        let mut registered: Vec<&str> = RELEASE_HOST_CONTRACTS
            .iter()
            .map(|contract| contract.method)
            .collect();
        registered.sort_unstable();
        let unique = registered.len();
        registered.dedup();
        assert_eq!(registered.len(), unique, "one row per method");
        assert_eq!(
            registered,
            [
                "release.diff",
                "release.evidence",
                "release.published_check",
                "release.sign_status",
                "release.upload_dry_run",
                "release.verify",
            ],
            "the six tool-side release methods and no other"
        );
        let mut problems = Vec::new();
        for contract in RELEASE_HOST_CONTRACTS {
            if !serde_json::from_str::<Value>(contract.example).is_ok_and(|value| value.is_object()) {
                problems.push(format!("{}: example is not a JSON object", contract.method));
            }
            let mut sorted = contract.errors.to_vec();
            sorted.sort_unstable();
            sorted.dedup();
            if sorted != contract.errors {
                problems.push(format!("{}: errors are not sorted and unique", contract.method));
            }
            for code in contract.errors {
                if !is_error_code(code) || UNIVERSAL_ERRORS.contains(code) {
                    problems.push(format!("{}: bad code `{code}`", contract.method));
                }
                if crate::error_codes::lookup(code).is_none() {
                    problems.push(format!(
                        "{}: errors.explain does not know `{code}`",
                        contract.method
                    ));
                }
            }
            if crate::schema::method(contract.method).is_some() {
                problems.push(format!("{}: is still a runtime schema method", contract.method));
            }
            if EXTENSION_CONTRACTS.iter().any(|c| c.method == contract.method) {
                problems.push(format!("{}: is not a built-in extension method", contract.method));
            }
        }
        assert!(
            problems.is_empty(),
            "release host contracts:\n{}",
            problems.join("\n")
        );
        assert_eq!(
            contract("release.verify").map(|c| c.method),
            Some("release.verify"),
            "the lookup reaches the host table"
        );
    }

    /// `editor.dsp_audition` (ADR-10787) is a heavy host contract: sorted lowercase codes, its two
    /// new codes explained by `errors.explain`, and an example inside its limits.
    #[test]
    fn editor_dsp_audition_is_a_heavy_host_contract() {
        let found = contract("editor.dsp_audition").expect("contract");
        assert_eq!(found.cost, Cost::Heavy);
        let mut sorted = found.errors.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted, found.errors, "sorted and unique");
        assert!(
            found
                .errors
                .iter()
                .all(|c| is_error_code(c) && !UNIVERSAL_ERRORS.contains(c))
        );
        for code in ["dsp_audition_mixer_down", "dsp_bad_probe"] {
            assert!(found.errors.contains(&code), "{code}");
            assert!(
                crate::error_codes::lookup(code).is_some(),
                "errors.explain knows {code}"
            );
        }
        assert!(check_params(Some(found), &found.example_json()).is_ok());
        assert!(
            crate::schema::method("editor.dsp_audition").is_none(),
            "an editor host method"
        );
    }
}
