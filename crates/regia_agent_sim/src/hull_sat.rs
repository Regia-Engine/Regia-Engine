// SPDX-License-Identifier: MPL-2.0
//! Stateless agent handlers for face-only convex-hull SAT collision and per-part hull import
//! (`regia_phys_core::collide::HullSatSolver`, `regia_phys_core::geom::CollisionModel`,
//! ADR-15577):
//!
//! - `physics.hull_model_import`: import or build a per-part [`CollisionModel`] from binary bytes
//!   (canonical `RGCOLM01` or any caller-specified 8-byte magic header) or named point clouds,
//!   returning part counts, bounds, FNV-1a fingerprint, and optional canonical bytes.
//! - `physics.hull_sat_step`: run [`HullSatSolver`] over bodies, registered hulls, static bounds
//!   and floor, and optional ground impacts, returning final body states, contacts, damages,
//!   impacts, counters, and a deterministic Strict `state_hash`.
//!
//! Error codes: `hull_model_bad_bytes`, `hull_model_bad_magic`, `hull_model_empty`,
//! `hull_sat_bad_params`, `hull_sat_steps_limit`. See `book/agents/phys-hull-sat.md`.

use std::collections::{BTreeMap, BTreeSet};

use regia_phys_core::arena::EntityId;
use regia_phys_core::collide::{
    ColliderShape, ContactRecord, ContactRetention, ContactSolver, ContactStatics, GroundImpactKind,
    HullRegistry, HullSatAllow, HullSatBody, HullSatMeta, HullSatParams, HullSatSolver, HullSatWorld,
    ImpactDamageKind, ImpactDamageMass, PairMaterial, ResponseRule,
};
use regia_phys_core::det_math::Mode;
use regia_phys_core::geom::{CollisionModel, DecodeError, HullParams, MAGIC};
use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::linalg::Vec3;
use regia_phys_core::types::Basis3;
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

const GUIDE_HINT: &str = "see book/agents/phys-hull-sat.md for parameters and error codes";
/// Maximum steps accepted by `physics.hull_sat_step`.
#[doc(hidden)]
pub const MAX_STEPS: u32 = 600;
/// Maximum bodies accepted by `physics.hull_sat_step`.
const MAX_BODIES: usize = 128;
/// Maximum hull models accepted by `physics.hull_sat_step`.
const MAX_HULL_MODELS: usize = 32;
/// Maximum parts in one point-cloud hull build.
const MAX_PARTS: usize = 128;
/// Maximum points per part in one point-cloud hull build.
const MAX_POINTS_PER_PART: usize = 4096;
/// Maximum hex length for binary collision model payloads (1 MiB decoded).
const MAX_BYTES_HEX: usize = 2 * 1024 * 1024;
/// Maximum ground impacts accepted in one call.
const MAX_GROUND_IMPACTS: usize = 128;

fn err_code(code: &'static str, field: Option<&str>, message: impl Into<String>) -> RpcError {
    let msg = message.into();
    let mut err = RpcError::new(INVALID_PARAMS, code, format!("[{code}] {msg}"), GUIDE_HINT);
    if let Some(Value::Object(data)) = err.data.as_mut() {
        data.insert("reason".into(), Value::String(code.into()));
        if let Some(f) = field {
            data.insert("field".into(), Value::String(f.into()));
        }
    }
    err
}

fn bad_params(field: &str, message: impl Into<String>) -> RpcError {
    err_code("hull_sat_bad_params", Some(field), message)
}

fn decode_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode_hex(hex: &str, field: &str, code: &'static str) -> Result<Vec<u8>, RpcError> {
    let bytes = hex.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return Err(err_code(
            code,
            Some(field),
            format!("`{field}` must have an even number of hex digits"),
        ));
    }
    let (pairs, _) = bytes.as_chunks::<2>();
    let mut out = Vec::with_capacity(pairs.len());
    for pair in pairs {
        let hi = decode_hex_nibble(pair[0]).ok_or_else(|| {
            err_code(
                code,
                Some(field),
                format!("`{field}` contains non-hex characters"),
            )
        })?;
        let lo = decode_hex_nibble(pair[1]).ok_or_else(|| {
            err_code(
                code,
                Some(field),
                format!("`{field}` contains non-hex characters"),
            )
        })?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(char::from(HEX[usize::from(b >> 4)]));
        out.push(char::from(HEX[usize::from(b & 0x0f)]));
    }
    out
}

fn req_f32(val: &Value, field: &str) -> Result<f32, RpcError> {
    let n = val
        .as_f64()
        .ok_or_else(|| bad_params(field, format!("`{field}` must be a finite number")))?;
    let f = n as f32;
    if !f.is_finite() {
        return Err(bad_params(field, format!("`{field}` must be finite")));
    }
    Ok(f)
}

fn opt_f32(
    map: &serde_json::Map<String, Value>,
    key: &str,
    field: &str,
    default: f32,
) -> Result<f32, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => req_f32(v, field),
    }
}

fn opt_bool(
    map: &serde_json::Map<String, Value>,
    key: &str,
    field: &str,
    default: bool,
) -> Result<bool, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(bad_params(field, format!("`{field}` must be a boolean"))),
    }
}

fn opt_u32(
    map: &serde_json::Map<String, Value>,
    key: &str,
    field: &str,
    default: u32,
) -> Result<u32, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| bad_params(field, format!("`{field}` must be a non-negative 32-bit integer"))),
    }
}

fn parse_vec3(val: &Value, field: &str) -> Result<Vec3, RpcError> {
    let arr = val
        .as_array()
        .filter(|a| a.len() == 3)
        .ok_or_else(|| bad_params(field, format!("`{field}` must be an array of 3 finite numbers")))?;
    Ok(Vec3::new(
        req_f32(&arr[0], field)?,
        req_f32(&arr[1], field)?,
        req_f32(&arr[2], field)?,
    ))
}

fn parse_f32x3(val: &Value, field: &str) -> Result<[f32; 3], RpcError> {
    let v = parse_vec3(val, field)?;
    Ok([v.x, v.y, v.z])
}

fn parse_magic(val: Option<&Value>, field: &str) -> Result<[u8; 8], RpcError> {
    let Some(v) = val.filter(|v| !v.is_null()) else {
        return Ok(*MAGIC);
    };
    let s = v.as_str().ok_or_else(|| {
        err_code(
            "hull_model_bad_magic",
            Some(field),
            "`magic_hex` must be a 16-char hex string",
        )
    })?;
    let bytes = decode_hex(s, field, "hull_model_bad_magic")?;
    let arr: [u8; 8] = bytes.try_into().map_err(|_| {
        err_code(
            "hull_model_bad_magic",
            Some(field),
            "`magic_hex` must decode to exactly 8 bytes (16 hex characters)",
        )
    })?;
    Ok(arr)
}

fn parse_hull_params(val: Option<&Value>, field: &str) -> Result<HullParams, RpcError> {
    let mut hp = HullParams::default();
    let Some(v) = val.filter(|v| !v.is_null()) else {
        return Ok(hp);
    };
    let obj = v
        .as_object()
        .ok_or_else(|| bad_params(field, format!("`{field}` must be an object")))?;
    hp.max_vertices = opt_u32(
        obj,
        "max_vertices",
        &format!("{field}.max_vertices"),
        hp.max_vertices,
    )?;
    hp.tolerance = opt_f32(obj, "tolerance", &format!("{field}.tolerance"), hp.tolerance)?;
    hp.flat_thickness = opt_f32(
        obj,
        "flat_thickness",
        &format!("{field}.flat_thickness"),
        hp.flat_thickness,
    )?;
    if hp.tolerance < 0.0 {
        return Err(bad_params(
            &format!("{field}.tolerance"),
            "tolerance must be >= 0",
        ));
    }
    if hp.flat_thickness <= 0.0 {
        return Err(bad_params(
            &format!("{field}.flat_thickness"),
            "flat_thickness must be > 0",
        ));
    }
    Ok(hp)
}

fn parse_collision_model(
    obj: &serde_json::Map<String, Value>,
    prefix: &str,
) -> Result<CollisionModel, RpcError> {
    let has_bytes = obj.get("bytes_hex").is_some_and(|v| !v.is_null());
    let has_parts = obj.get("parts").is_some_and(|v| !v.is_null());
    match (has_bytes, has_parts) {
        (true, false) => {
            let field = format!("{prefix}bytes_hex");
            let hex = obj.get("bytes_hex").and_then(Value::as_str).ok_or_else(|| {
                err_code(
                    "hull_model_bad_bytes",
                    Some(&field),
                    "`bytes_hex` must be a hex string",
                )
            })?;
            if hex.len() > MAX_BYTES_HEX {
                return Err(err_code(
                    "hull_model_bad_bytes",
                    Some(&field),
                    format!("`bytes_hex` exceeds {MAX_BYTES_HEX} hex characters"),
                ));
            }
            let bytes = decode_hex(hex, &field, "hull_model_bad_bytes")?;
            let magic_field = format!("{prefix}magic_hex");
            let magic = parse_magic(obj.get("magic_hex"), &magic_field)?;
            let model = CollisionModel::decode_with_magic(&bytes, &magic).map_err(|e| match e {
                DecodeError::Invalid("magic") => err_code(
                    "hull_model_bad_magic",
                    Some(&magic_field),
                    "binary model header did not match expected 8-byte magic",
                ),
                other => err_code("hull_model_bad_bytes", Some(&field), other.to_string()),
            })?;
            if model.parts.is_empty() {
                return Err(err_code(
                    "hull_model_empty",
                    Some(&field),
                    "decoded collision model contains no parts",
                ));
            }
            Ok(model)
        }
        (false, true) => {
            let parts_field = format!("{prefix}parts");
            let arr = obj
                .get("parts")
                .and_then(Value::as_array)
                .ok_or_else(|| bad_params(&parts_field, "`parts` must be an array"))?;
            if arr.is_empty() {
                return Err(err_code(
                    "hull_model_empty",
                    Some(&parts_field),
                    "`parts` must not be empty",
                ));
            }
            if arr.len() > MAX_PARTS {
                return Err(bad_params(
                    &parts_field,
                    format!("`parts` holds at most {MAX_PARTS} entries"),
                ));
            }
            let hp = parse_hull_params(obj.get("hull_params"), &format!("{prefix}hull_params"))?;
            let mut owned: Vec<(String, Vec<[f32; 3]>)> = Vec::with_capacity(arr.len());
            for (idx, item) in arr.iter().enumerate() {
                let item_field = format!("{parts_field}[{idx}]");
                let po = item
                    .as_object()
                    .ok_or_else(|| bad_params(&item_field, "each part must be an object"))?;
                let name = crate::params::opt_str(po, "name")?.unwrap_or("part").to_owned();
                let pts_field = format!("{item_field}.points");
                let pts_val = po
                    .get("points")
                    .and_then(Value::as_array)
                    .ok_or_else(|| bad_params(&pts_field, "`points` must be an array of [x, y, z]"))?;
                if pts_val.len() > MAX_POINTS_PER_PART {
                    return Err(bad_params(
                        &pts_field,
                        format!("part has more than {MAX_POINTS_PER_PART} points"),
                    ));
                }
                let mut pts = Vec::with_capacity(pts_val.len());
                for (pi, pv) in pts_val.iter().enumerate() {
                    pts.push(parse_f32x3(pv, &format!("{pts_field}[{pi}]"))?);
                }
                owned.push((name, pts));
            }
            let refs: Vec<(&str, &[[f32; 3]])> =
                owned.iter().map(|(n, p)| (n.as_str(), p.as_slice())).collect();
            CollisionModel::from_part_points(&refs, &hp).ok_or_else(|| {
                err_code(
                    "hull_model_empty",
                    Some(&parts_field),
                    "no part produced a valid 3D convex hull (need at least 4 non-collinear points)",
                )
            })
        }
        _ => Err(bad_params(
            prefix.trim_end_matches('.'),
            "provide exactly one of `bytes_hex` or `parts`",
        )),
    }
}

/// `physics.hull_model_import`: import or build a per-part [`CollisionModel`] and inspect its
/// bounds, parts, and canonical FNV-1a fingerprint.
pub fn hull_model_import(params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::debug_span!("physics.hull_model_import").entered();
    let obj = params
        .as_object()
        .ok_or_else(|| bad_params("params", "parameters must be a JSON object"))?;
    let encode_canonical = opt_bool(obj, "encode_canonical", "encode_canonical", false)?;
    let model = parse_collision_model(obj, "")?;
    let canonical = model
        .encode()
        .map_err(|e| err_code("hull_model_bad_bytes", None, e.to_string()))?;
    let fingerprint = model
        .fingerprint()
        .map_err(|e| err_code("hull_model_bad_bytes", None, e.to_string()))?;
    let parts_json: Vec<Value> = model
        .parts
        .iter()
        .map(|p| {
            json!({
                "name": p.name,
                "vertices": p.vertices.len(),
                "planes": p.planes.len(),
                "edges": p.edges.len(),
                "centre": p.centre,
                "radius": p.radius,
            })
        })
        .collect();
    let mut out = json!({
        "ok": true,
        "part_count": model.parts.len(),
        "vertex_count": model.vertex_count(),
        "centre": model.centre,
        "radius": model.radius,
        "lo": model.lo,
        "hi": model.hi,
        "fingerprint": format!("{fingerprint:016x}"),
        "parts": parts_json,
    });
    if encode_canonical {
        out["canonical_hex"] = Value::String(encode_hex(&canonical));
    }
    Ok(out)
}

struct SimpleStatics {
    bounds: Option<[f32; 4]>,
    floor_y: f32,
}

impl ContactStatics for SimpleStatics {
    fn bounds(&self) -> Option<[f32; 4]> {
        self.bounds
    }

    fn floor_after_motion(&self, _from: Vec3, _to: Vec3) -> f32 {
        self.floor_y
    }
}

fn parse_basis(val: Option<&Value>, field: &str) -> Result<Basis3, RpcError> {
    let Some(v) = val.filter(|v| !v.is_null()) else {
        return Ok(Basis3::IDENTITY);
    };
    let obj = v
        .as_object()
        .ok_or_else(|| bad_params(field, "`rotation` must be an object { right, up, front }"))?;
    let right = parse_vec3(
        obj.get("right")
            .ok_or_else(|| bad_params(&format!("{field}.right"), "missing `right`"))?,
        &format!("{field}.right"),
    )?;
    let up = parse_vec3(
        obj.get("up")
            .ok_or_else(|| bad_params(&format!("{field}.up"), "missing `up`"))?,
        &format!("{field}.up"),
    )?;
    let front = parse_vec3(
        obj.get("front")
            .ok_or_else(|| bad_params(&format!("{field}.front"), "missing `front`"))?,
        &format!("{field}.front"),
    )?;
    Ok(Basis3 { right, up, front })
}

fn parse_shape(val: &Value, field: &str) -> Result<ColliderShape, RpcError> {
    let obj = val
        .as_object()
        .ok_or_else(|| bad_params(field, "`shape` must be an object"))?;
    let kind = obj
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| bad_params(&format!("{field}.kind"), "`shape.kind` must be a string"))?;
    match kind {
        "none" => Ok(ColliderShape::None),
        "sphere" => {
            let radius = req_f32(
                obj.get("radius")
                    .ok_or_else(|| bad_params(&format!("{field}.radius"), "missing sphere `radius`"))?,
                &format!("{field}.radius"),
            )?;
            if radius <= 0.0 {
                return Err(bad_params(
                    &format!("{field}.radius"),
                    "sphere radius must be > 0",
                ));
            }
            Ok(ColliderShape::Sphere { radius })
        }
        "box" => {
            let centre = match obj.get("centre") {
                None | Some(Value::Null) => [0.0; 3],
                Some(v) => parse_f32x3(v, &format!("{field}.centre"))?,
            };
            let half = parse_f32x3(
                obj.get("half")
                    .ok_or_else(|| bad_params(&format!("{field}.half"), "missing box `half`"))?,
                &format!("{field}.half"),
            )?;
            if half.iter().any(|&h| h <= 0.0) {
                return Err(bad_params(
                    &format!("{field}.half"),
                    "box half extents must be > 0",
                ));
            }
            Ok(ColliderShape::Box { centre, half })
        }
        "hull" => {
            let centre = match obj.get("centre") {
                None | Some(Value::Null) => [0.0; 3],
                Some(v) => parse_f32x3(v, &format!("{field}.centre"))?,
            };
            let radius = req_f32(
                obj.get("radius")
                    .ok_or_else(|| bad_params(&format!("{field}.radius"), "missing hull `radius`"))?,
                &format!("{field}.radius"),
            )?;
            if radius <= 0.0 {
                return Err(bad_params(&format!("{field}.radius"), "hull radius must be > 0"));
            }
            let wall = opt_f32(obj, "wall", &format!("{field}.wall"), radius)?;
            Ok(ColliderShape::Hull { centre, radius, wall })
        }
        _ => Err(bad_params(
            &format!("{field}.kind"),
            format!("unknown shape kind `{kind}` (expected none, sphere, box, or hull)"),
        )),
    }
}

fn parse_solver_params(preset: Option<&str>, overrides: Option<&Value>) -> Result<HullSatParams, RpcError> {
    let mut p = match preset {
        None | Some("default") => HullSatParams::default(),
        Some("hover_legacy") => HullSatParams::hover_legacy(),
        Some("hover_capture") => HullSatParams::hover_capture(),
        Some("hover_observed") => HullSatParams::hover_observed(),
        Some(other) => {
            return Err(bad_params(
                "preset",
                format!(
                    "unknown preset `{other}` (expected default, hover_legacy, hover_capture, or hover_observed)"
                ),
            ));
        }
    };
    let Some(val) = overrides.filter(|v| !v.is_null()) else {
        return Ok(p);
    };
    let obj = val
        .as_object()
        .ok_or_else(|| bad_params("params", "`params` must be an object"))?;
    if obj.contains_key("cell") {
        let cell = opt_f32(obj, "cell", "params.cell", p.step.contact.cell)?;
        if cell <= 0.0 {
            return Err(bad_params("params.cell", "cell must be > 0"));
        }
        p.step.contact.cell = cell;
    }
    p.step.contact.edge_axes = opt_bool(obj, "edge_axes", "params.edge_axes", p.step.contact.edge_axes)?;
    p.step.contact.collided_speed2 = opt_f32(
        obj,
        "collided_speed2",
        "params.collided_speed2",
        p.step.contact.collided_speed2,
    )?;
    p.step.contact.sphere_face_slack = opt_f32(
        obj,
        "sphere_face_slack",
        "params.sphere_face_slack",
        p.step.contact.sphere_face_slack,
    )?;
    if obj.contains_key("solver_passes") {
        let passes = opt_u32(
            obj,
            "solver_passes",
            "params.solver_passes",
            p.step.response.solver_passes,
        )?;
        if passes == 0 || passes > 32 {
            return Err(bad_params(
                "params.solver_passes",
                "solver_passes must be in 1..=32",
            ));
        }
        p.step.response.solver_passes = passes;
    }
    if obj.contains_key("restitution") {
        let e = opt_f32(
            obj,
            "restitution",
            "params.restitution",
            p.step.response.restitution,
        )?;
        p.step.response.restitution = e;
        p.moving.restitution = e;
        p.fixed.restitution = e;
        p.foot.restitution = e;
    }
    if obj.contains_key("friction") {
        let f = opt_f32(obj, "friction", "params.friction", p.step.response.friction)?;
        p.step.response.friction = f;
        p.moving.friction = f;
        p.fixed.friction = f;
        p.foot.friction = f;
    }
    if obj.contains_key("keep") {
        let k = opt_f32(obj, "keep", "params.keep", p.step.response.keep)?;
        p.step.response.keep = k;
        p.moving.keep = k;
        p.fixed.keep = k;
        p.foot.keep = k;
    }
    if let Some(m) = crate::params::opt_object(obj, "moving")? {
        p.moving = PairMaterial::new(
            opt_f32(
                m,
                "restitution",
                "params.moving.restitution",
                p.moving.restitution,
            )?,
            opt_f32(m, "friction", "params.moving.friction", p.moving.friction)?,
            opt_f32(m, "keep", "params.moving.keep", p.moving.keep)?,
        );
    }
    if let Some(m) = crate::params::opt_object(obj, "fixed")? {
        p.fixed = PairMaterial::new(
            opt_f32(m, "restitution", "params.fixed.restitution", p.fixed.restitution)?,
            opt_f32(m, "friction", "params.fixed.friction", p.fixed.friction)?,
            opt_f32(m, "keep", "params.fixed.keep", p.fixed.keep)?,
        );
    }
    p.step.response.rest_speed = opt_f32(obj, "rest_speed", "params.rest_speed", p.step.response.rest_speed)?;
    p.step.response.slop = opt_f32(obj, "slop", "params.slop", p.step.response.slop)?;
    p.step.response.max_push = opt_f32(obj, "max_push", "params.max_push", p.step.response.max_push)?;
    p.step.response.vertical_normal = opt_f32(
        obj,
        "vertical_normal",
        "params.vertical_normal",
        p.step.response.vertical_normal,
    )?;
    p.step.response.min_horizontal = opt_f32(
        obj,
        "min_horizontal",
        "params.min_horizontal",
        p.step.response.min_horizontal,
    )?;
    p.step.response.fixed_body_mass = opt_f32(
        obj,
        "fixed_body_mass",
        "params.fixed_body_mass",
        p.step.response.fixed_body_mass,
    )?;
    p.sweep_enabled = opt_bool(obj, "sweep_enabled", "params.sweep_enabled", p.sweep_enabled)?;
    p.impact_damage.hover_landing_damage = opt_bool(
        obj,
        "hover_landing_damage",
        "params.hover_landing_damage",
        p.impact_damage.hover_landing_damage,
    )?;
    p.impact_damage.friendly_fire_moving = opt_bool(
        obj,
        "friendly_fire_moving",
        "params.friendly_fire_moving",
        p.impact_damage.friendly_fire_moving,
    )?;
    p.impact_damage.score_floor_clamp = opt_bool(
        obj,
        "score_floor_clamp",
        "params.score_floor_clamp",
        p.impact_damage.score_floor_clamp,
    )?;
    if let Some(dm) = obj.get("damage_mass").filter(|v| !v.is_null()) {
        let mass = req_f32(dm, "params.damage_mass")?;
        if mass <= 0.0 {
            return Err(bad_params(
                "params.damage_mass",
                "`params.damage_mass` must be positive and finite",
            ));
        }
        p.impact_damage = p.impact_damage.with_nominal_mass(mass);
    }
    if let Some(mr) = obj.get("damage_mass_source").filter(|v| !v.is_null()) {
        p.impact_damage.mass_source = if let Some(s) = mr.as_str() {
            match s {
                "nominal" => ImpactDamageMass::Nominal,
                "self_mass" => ImpactDamageMass::SelfMass,
                "striker" => ImpactDamageMass::Striker,
                _ => {
                    return Err(bad_params(
                        "params.damage_mass_source",
                        format!(
                            "unknown damage_mass_source `{s}` (expected nominal, striker, self_mass, or {{\"fixed\": mass}})"
                        ),
                    ));
                }
            }
        } else if let Some(map) = mr.as_object() {
            let fixed = map
                .get("fixed")
                .ok_or_else(|| bad_params("params.damage_mass_source", "expected `{\"fixed\": mass}`"))?;
            let mass = req_f32(fixed, "params.damage_mass_source.fixed")?;
            if mass <= 0.0 {
                return Err(bad_params(
                    "params.damage_mass_source.fixed",
                    "`params.damage_mass_source.fixed` must be positive and finite",
                ));
            }
            ImpactDamageMass::Fixed(mass)
        } else {
            return Err(bad_params(
                "params.damage_mass_source",
                "`params.damage_mass_source` must be a string or `{\"fixed\": mass}`",
            ));
        };
    }
    if let Some(rule) = obj.get("rule").filter(|v| !v.is_null()) {
        let s = rule.as_str().ok_or_else(|| {
            bad_params(
                "params.rule",
                "`params.rule` must be \"energy_safe\" or \"legacy\"",
            )
        })?;
        p.step.response.rule = match s {
            "energy_safe" => ResponseRule::EnergySafe,
            "legacy" => ResponseRule::Legacy,
            _ => {
                return Err(bad_params(
                    "params.rule",
                    format!("unknown rule `{s}` (expected energy_safe or legacy)"),
                ));
            }
        };
    }
    Ok(p)
}

fn damage_kind_str(kind: ImpactDamageKind) -> &'static str {
    match kind {
        ImpactDamageKind::Ram => "ram",
        ImpactDamageKind::TerrainHit => "terrain_hit",
        ImpactDamageKind::HardLanding => "hard_landing",
    }
}

fn contact_json(c: &ContactRecord) -> Value {
    json!({
        "a": c.a.index,
        "b": c.b.index,
        "normal": [c.normal.x, c.normal.y, c.normal.z],
        "point": [c.point.x, c.point.y, c.point.z],
        "penetration": c.penetration,
        "closing_speed": c.closing_speed,
        "normal_impulse": c.normal_impulse,
    })
}

/// The `retention` option: last-accepted retention for the bodies flagged `single_contact`.
struct Retain {
    rule: ContactRetention,
    single: BTreeSet<EntityId>,
}

impl HullSatAllow for Retain {
    fn allow_pair(&mut self, _: &HullSatBody, _: &HullSatBody) -> bool {
        true
    }
    fn retention(&self) -> ContactRetention {
        self.rule
    }
    fn single_contact(&self, body: &HullSatBody) -> bool {
        self.single.contains(&body.id)
    }
}

fn parse_retention(val: Option<&Value>) -> Result<ContactRetention, RpcError> {
    let Some(val) = val.filter(|v| !v.is_null()) else {
        return Ok(ContactRetention::All);
    };
    let obj = val
        .as_object()
        .ok_or_else(|| bad_params("retention", "`retention` must be an object"))?;
    let rest_speed = opt_f32(obj, "rest_speed", "retention.rest_speed", 0.0)?;
    if rest_speed < 0.0 {
        return Err(bad_params("retention.rest_speed", "rest_speed must be >= 0"));
    }
    let bad_rule = || {
        bad_params(
            "retention.rule",
            "`retention.rule` must be \"all\" or \"last_accepted\"",
        )
    };
    match crate::params::opt_str(obj, "rule").map_err(|_| bad_rule())? {
        Some("all") => Ok(ContactRetention::All),
        Some("last_accepted") => Ok(ContactRetention::LastAccepted { rest_speed }),
        _ => Err(bad_rule()),
    }
}

/// `physics.hull_sat_step`: step [`HullSatSolver`] headlessly in [`Mode::Strict`] over the
/// supplied bodies, imported per-part hulls, static floor/bounds, and optional ground impacts.
pub fn hull_sat_step(params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::debug_span!("physics.hull_sat_step").entered();
    let _fp = Mode::Strict.enter_step();
    let obj = params
        .as_object()
        .ok_or_else(|| bad_params("params", "parameters must be a JSON object"))?;

    let steps = match obj.get("steps") {
        None | Some(Value::Null) => 1u32,
        Some(v) => match v.as_u64() {
            Some(n) if (1..=u64::from(MAX_STEPS)).contains(&n) => n as u32,
            _ => {
                return Err(err_code(
                    "hull_sat_steps_limit",
                    Some("steps"),
                    format!("`steps` must be an integer in 1..={MAX_STEPS}"),
                ));
            }
        },
    };
    let dt = opt_f32(obj, "dt", "dt", 1.0 / 60.0)?;
    if dt <= 0.0 || dt > 1.0 {
        return Err(bad_params("dt", "`dt` must be in (0, 1]"));
    }
    let integrate = opt_bool(obj, "integrate", "integrate", steps > 1)?;

    let preset = match obj.get("preset") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => return Err(bad_params("preset", "`preset` must be a string")),
    };
    let mut solver_params = parse_solver_params(preset, obj.get("params"))?;
    solver_params.dt = dt;
    let mut retain = Retain {
        rule: parse_retention(obj.get("retention"))?,
        single: BTreeSet::new(),
    };

    let mut registry = HullRegistry::new();
    let mut hull_fingerprints: BTreeMap<String, String> = BTreeMap::new();
    if let Some(hulls_val) = obj.get("hulls").filter(|v| !v.is_null()) {
        let hulls_map = hulls_val
            .as_object()
            .ok_or_else(|| bad_params("hulls", "`hulls` must be an object mapping key -> model"))?;
        if hulls_map.len() > MAX_HULL_MODELS {
            return Err(bad_params(
                "hulls",
                format!("`hulls` holds at most {MAX_HULL_MODELS} models"),
            ));
        }
        for (key, model_val) in hulls_map {
            let mo = model_val
                .as_object()
                .ok_or_else(|| bad_params(&format!("hulls.{key}"), "hull entry must be an object"))?;
            let model = parse_collision_model(mo, &format!("hulls.{key}."))?;
            let fp = model.fingerprint().map_err(|e| {
                err_code(
                    "hull_model_bad_bytes",
                    Some(&format!("hulls.{key}")),
                    e.to_string(),
                )
            })?;
            hull_fingerprints.insert(key.to_ascii_lowercase(), format!("{fp:016x}"));
            registry.register(key, model);
        }
    }

    let bodies_arr = obj
        .get("bodies")
        .and_then(Value::as_array)
        .ok_or_else(|| bad_params("bodies", "`bodies` must be a non-empty array"))?;
    if bodies_arr.is_empty() || bodies_arr.len() > MAX_BODIES {
        return Err(bad_params(
            "bodies",
            format!("`bodies` must contain between 1 and {MAX_BODIES} entries"),
        ));
    }

    let mut bodies: Vec<HullSatBody> = Vec::with_capacity(bodies_arr.len());
    for (idx, item) in bodies_arr.iter().enumerate() {
        let bf = format!("bodies[{idx}]");
        let bo = item
            .as_object()
            .ok_or_else(|| bad_params(&bf, "each body must be an object"))?;
        let id = EntityId {
            index: opt_u32(bo, "id", &format!("{bf}.id"), idx as u32)?,
            generation: opt_u32(bo, "generation", &format!("{bf}.generation"), 0)?,
        };
        let position = parse_vec3(
            bo.get("position")
                .ok_or_else(|| bad_params(&format!("{bf}.position"), "missing `position`"))?,
            &format!("{bf}.position"),
        )?;
        let start = match bo.get("start") {
            None | Some(Value::Null) => position,
            Some(v) => parse_vec3(v, &format!("{bf}.start"))?,
        };
        let velocity = match bo.get("velocity") {
            None | Some(Value::Null) => Vec3::ZERO,
            Some(v) => parse_vec3(v, &format!("{bf}.velocity"))?,
        };
        let rotation = parse_basis(bo.get("rotation"), &format!("{bf}.rotation"))?;
        let shape = parse_shape(
            bo.get("shape")
                .ok_or_else(|| bad_params(&format!("{bf}.shape"), "missing `shape`"))?,
            &format!("{bf}.shape"),
        )?;
        let mass = opt_f32(bo, "mass", &format!("{bf}.mass"), 1500.0)?;
        if mass <= 0.0 {
            return Err(bad_params(&format!("{bf}.mass"), "mass must be > 0"));
        }
        let moving = opt_bool(bo, "moving", &format!("{bf}.moving"), true)?;
        let hull_key = match bo.get("hull_key") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => {
                return Err(bad_params(
                    &format!("{bf}.hull_key"),
                    "`hull_key` must be a string",
                ));
            }
        };
        let team_u32 = opt_u32(bo, "team", &format!("{bf}.team"), 0)?;
        let team = u8::try_from(team_u32)
            .map_err(|_| bad_params(&format!("{bf}.team"), "`team` must be in 0..=255"))?;
        let aloft = opt_bool(bo, "aloft", &format!("{bf}.aloft"), false)?;
        let foot = opt_bool(bo, "foot", &format!("{bf}.foot"), false)?;
        let slippery = opt_bool(bo, "slippery", &format!("{bf}.slippery"), foot)?;
        let graced = opt_bool(bo, "graced", &format!("{bf}.graced"), false)?;
        if opt_bool(bo, "single_contact", &format!("{bf}.single_contact"), false)? {
            retain.single.insert(id);
        }
        let meta = HullSatMeta {
            hull_key,
            team,
            aloft,
            slippery,
            foot,
            graced,
            ..HullSatMeta::default()
        };
        let mut body = HullSatBody::new(id, position, rotation, shape, mass, moving, meta);
        body.start = start;
        body.velocity = velocity;
        bodies.push(body);
    }

    let mut statics = SimpleStatics {
        bounds: None,
        floor_y: f32::NEG_INFINITY,
    };
    if let Some(sv) = obj.get("statics").filter(|v| !v.is_null()) {
        let so = sv
            .as_object()
            .ok_or_else(|| bad_params("statics", "`statics` must be an object"))?;
        if let Some(bv) = so.get("bounds").filter(|v| !v.is_null()) {
            let arr = bv
                .as_array()
                .filter(|a| a.len() == 4)
                .ok_or_else(|| bad_params("statics.bounds", "`bounds` must be [x0, x1, z0, z1]"))?;
            let b = [
                req_f32(&arr[0], "statics.bounds")?,
                req_f32(&arr[1], "statics.bounds")?,
                req_f32(&arr[2], "statics.bounds")?,
                req_f32(&arr[3], "statics.bounds")?,
            ];
            if b[0] > b[1] || b[2] > b[3] {
                return Err(bad_params(
                    "statics.bounds",
                    "`bounds` requires x0 <= x1 and z0 <= z1",
                ));
            }
            statics.bounds = Some(b);
        }
        if so.get("floor_y").is_some_and(|v| !v.is_null()) {
            statics.floor_y = opt_f32(so, "floor_y", "statics.floor_y", f32::NEG_INFINITY)?;
        }
    }

    let mut ground_impacts: Vec<(EntityId, GroundImpactKind, f32, f32, Option<f32>)> = Vec::new();
    if let Some(gv) = obj.get("ground_impacts").filter(|v| !v.is_null()) {
        let arr = gv
            .as_array()
            .ok_or_else(|| bad_params("ground_impacts", "`ground_impacts` must be an array"))?;
        if arr.len() > MAX_GROUND_IMPACTS {
            return Err(bad_params(
                "ground_impacts",
                format!("`ground_impacts` holds at most {MAX_GROUND_IMPACTS} entries"),
            ));
        }
        for (idx, item) in arr.iter().enumerate() {
            let gf = format!("ground_impacts[{idx}]");
            let go = item
                .as_object()
                .ok_or_else(|| bad_params(&gf, "each ground impact must be an object"))?;
            let body_id = EntityId {
                index: opt_u32(go, "body_id", &format!("{gf}.body_id"), 0)?,
                generation: 0,
            };
            let kind_str = go
                .get("kind")
                .and_then(Value::as_str)
                .ok_or_else(|| bad_params(&format!("{gf}.kind"), "`kind` must be a string"))?;
            let kind = match kind_str {
                "terrain_hit" => GroundImpactKind::TerrainHit,
                "hard_landing" => GroundImpactKind::HardLanding,
                _ => {
                    return Err(bad_params(
                        &format!("{gf}.kind"),
                        format!(
                            "unknown ground impact kind `{kind_str}` (expected terrain_hit or hard_landing)"
                        ),
                    ));
                }
            };
            let speed = req_f32(
                go.get("speed")
                    .ok_or_else(|| bad_params(&format!("{gf}.speed"), "missing `speed`"))?,
                &format!("{gf}.speed"),
            )?;
            let min_unhurt = opt_f32(go, "min_unhurt_speed", &format!("{gf}.min_unhurt_speed"), 0.0)?;
            let impact_mass = match go.get("mass").filter(|v| !v.is_null()) {
                Some(v) => Some(req_f32(v, &format!("{gf}.mass"))?),
                None => None,
            };
            ground_impacts.push((body_id, kind, speed, min_unhurt, impact_mass));
        }
    }

    let mut solver = HullSatSolver::new();
    let mut contacts = Vec::new();
    for tick in 0..u64::from(steps) {
        if integrate {
            for b in bodies.iter_mut().filter(|b| b.moving) {
                b.start = b.position;
                b.position += b.velocity.scale(dt);
            }
        }
        contacts.clear();
        let world = HullSatWorld {
            bodies: &mut bodies,
            hulls: &registry,
            statics: &statics,
            tick,
            allow: (retain.rule != ContactRetention::All).then_some(&mut retain as &mut dyn HullSatAllow),
        };
        let _ = solver.solve(world, &solver_params, &mut contacts);
    }

    for (body_id, kind, speed, min_unhurt, impact_mass) in ground_impacts {
        let _ = match impact_mass {
            Some(m) => solver.record_ground_impact_with_mass(
                body_id,
                kind,
                speed,
                min_unhurt,
                m,
                &solver_params.impact_damage,
            ),
            None => {
                solver.record_ground_impact(body_id, kind, speed, min_unhurt, &solver_params.impact_damage)
            }
        };
    }

    let stats = solver.last_stats();
    let mut mix = Mix::new_raw(u64::from_le_bytes(*b"RGHUSAT1"));
    solver_params.hash_into(&mut mix);
    solver.hash_into(&mut mix);
    for b in &bodies {
        b.hash_into(&mut mix);
    }
    for d in solver.damages() {
        d.body.index.hash_into(&mut mix);
        d.damage.hash_into(&mut mix);
        d.max_speed.hash_into(&mut mix);
    }
    let state_hash = mix.finish();

    let bodies_json: Vec<Value> = bodies
        .iter()
        .map(|b| {
            json!({
                "id": b.id.index,
                "generation": b.id.generation,
                "position": [b.position.x, b.position.y, b.position.z],
                "velocity": [b.velocity.x, b.velocity.y, b.velocity.z],
                "moving": b.moving,
            })
        })
        .collect();
    let contacts_json: Vec<Value> = contacts.iter().map(contact_json).collect();
    let dropped_json: Vec<Value> = solver.dropped().iter().map(contact_json).collect();
    let damages_json: Vec<Value> = solver
        .damages()
        .iter()
        .map(|d| {
            json!({
                "body_id": d.body.index,
                "damage": d.damage,
                "max_speed": d.max_speed,
                "kind": damage_kind_str(d.kind),
            })
        })
        .collect();
    let impacts_json: Vec<Value> = solver
        .impacts()
        .iter()
        .map(|i| {
            json!({
                "a": i.a.index,
                "b": i.b.index,
                "speed2": i.speed2,
            })
        })
        .collect();

    Ok(json!({
        "steps": steps,
        "state_hash": format!("{state_hash:016x}"),
        "bodies": bodies_json,
        "contacts": contacts_json,
        "dropped": dropped_json,
        "damages": damages_json,
        "impacts": impacts_json,
        "hull_fingerprints": hull_fingerprints,
        "stats": {
            "bodies": stats.collision.bodies,
            "pairs": stats.collision.pairs,
            "contacts": stats.collision.contacts,
            "max_depth": stats.collision.max_depth,
            "narrow_tests": stats.collision.narrow_tests,
            "narrow_reused": stats.collision.narrow_reused,
            "axis_tests": stats.collision.axis_tests,
            "axis_reused": stats.collision.axis_reused,
            "hulls": stats.collision.hulls,
            "hulls_kept": stats.collision.hulls_kept,
            "broadphase_limited": stats.collision.broadphase_limited,
            "rams": stats.impacts.rams,
            "max_ram_speed": stats.impacts.max_ram_speed,
            "landings": stats.impacts.landings,
            "max_landing_speed": stats.impacts.max_landing_speed,
            "terrain_hits": stats.impacts.terrain_hits,
            "max_terrain_speed": stats.impacts.max_terrain_speed,
            "total_damage": stats.impacts.damage,
        },
    }))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn box_points(lo: [f32; 3], hi: [f32; 3]) -> Vec<[f32; 3]> {
        let mut pts = Vec::with_capacity(8);
        for x in [lo[0], hi[0]] {
            for y in [lo[1], hi[1]] {
                for z in [lo[2], hi[2]] {
                    pts.push([x, y, z]);
                }
            }
        }
        pts
    }

    fn err_reason(e: &RpcError) -> Option<&str> {
        e.data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
    }

    #[test]
    fn hull_model_import_builds_and_round_trips_custom_magic() {
        let pts = box_points([-1.5, -1.0, -3.0], [1.5, 2.0, 3.0]);
        let wing = box_points([3.5, 1.0, -1.0], [5.5, 1.3, 1.0]);
        let built = hull_model_import(&json!({
            "parts": [
                { "name": "hull", "points": pts },
                { "name": "wing", "points": wing },
            ],
            "encode_canonical": true,
        }))
        .expect("build from parts");
        assert_eq!(built["ok"], json!(true));
        assert_eq!(built["part_count"], json!(2));
        assert_eq!(built["vertex_count"], json!(16));
        let canonical_hex = built["canonical_hex"].as_str().expect("canonical_hex");
        let mut bytes = decode_hex(canonical_hex, "canonical_hex", "hull_model_bad_bytes").expect("hex");
        let custom_magic = *b"EXTHUL01";
        bytes[..8].copy_from_slice(&custom_magic);

        let imported = hull_model_import(&json!({
            "bytes_hex": encode_hex(&bytes),
            "magic_hex": encode_hex(&custom_magic),
        }))
        .expect("import custom magic");
        assert_eq!(imported["fingerprint"], built["fingerprint"]);
        assert_eq!(imported["part_count"], json!(2));

        let wrong_magic = hull_model_import(&json!({
            "bytes_hex": encode_hex(&bytes),
        }))
        .expect_err("wrong magic");
        assert_eq!(err_reason(&wrong_magic), Some("hull_model_bad_magic"));
    }

    #[test]
    fn hull_sat_step_resolves_ram_and_reports_damage_and_hash() {
        let pts = box_points([-1.5, -1.0, -3.0], [1.5, 2.0, 3.0]);
        let req = json!({
            "preset": "hover_legacy",
            "hulls": {
                "tank": { "parts": [{ "name": "hull", "points": pts }] }
            },
            "bodies": [
                {
                    "id": 1,
                    "position": [0.0, 1.0, -2.8],
                    "start": [0.0, 1.0, -3.3],
                    "velocity": [0.0, 0.0, 30.0],
                    "shape": { "kind": "hull", "centre": [0.0, 0.5, 0.0], "radius": 4.0 },
                    "mass": 1500.0,
                    "moving": true,
                    "hull_key": "tank",
                    "team": 1
                },
                {
                    "id": 2,
                    "position": [0.0, 1.0, 2.8],
                    "start": [0.0, 1.0, 3.3],
                    "velocity": [0.0, 0.0, -30.0],
                    "shape": { "kind": "hull", "centre": [0.0, 0.5, 0.0], "radius": 4.0 },
                    "mass": 1500.0,
                    "moving": true,
                    "hull_key": "tank",
                    "team": 2
                }
            ],
            "steps": 1,
            "integrate": false,
            "ground_impacts": [
                { "body_id": 1, "kind": "terrain_hit", "speed": 20.0 }
            ]
        });
        let a = hull_sat_step(&req).expect("step");
        let b = hull_sat_step(&req).expect("repeat");
        assert_eq!(a, b);
        assert!(a["stats"]["contacts"].as_u64().expect("contacts") >= 1);
        assert_eq!(a["stats"]["rams"].as_u64().expect("rams"), 2);
        assert_eq!(a["stats"]["terrain_hits"].as_u64().expect("terrain_hits"), 1);
        assert_eq!(a["damages"].as_array().expect("damages").len(), 3);
    }

    #[test]
    fn hull_sat_step_keeps_only_the_last_contact_of_a_flagged_body() {
        let call = |retention: Value, single: bool| {
            let body = |id: u32, x: f32, vx: f32, single: bool| {
                json!({
                    "id": id, "position": [x, 1.0, 0.0], "velocity": [vx, 0.0, 0.0], "mass": 1500.0,
                    "shape": { "kind": "sphere", "radius": 1.0 }, "single_contact": single,
                })
            };
            hull_sat_step(&json!({
                "bodies": [body(0, -1.8, 5.0, false), body(1, 0.0, 0.0, single), body(2, 1.8, -5.0, false)],
                "retention": retention,
            }))
        };
        let plain = call(Value::Null, true).expect("no retention");
        crate::contract::assert_result_named("physics.hull_sat_step", &plain);
        assert_eq!(plain["contacts"].as_array().map(Vec::len), Some(2));
        assert_eq!(plain["dropped"], json!([]));
        assert_eq!(call(json!({"rule": "all"}), true).expect("all"), plain);
        let rule = json!({"rule": "last_accepted", "rest_speed": 0.001});
        assert_eq!(call(rule.clone(), false).expect("no flagged body"), plain);

        // Body 1 responds to the pair with body 2 only. Body 0 is not flagged, so the pair (0, 1) still
        // moves it and stays a contact.
        let kept = call(rule.clone(), true).expect("last accepted");
        assert_eq!(kept["contacts"].as_array().map(Vec::len), Some(2));
        assert_eq!(kept["dropped"], json!([]));
        let speed = |answer: &Value, i: usize| answer["bodies"][i]["velocity"][0].as_f64().expect("velocity");
        assert!(speed(&kept, 0) < 5.0, "{kept}");
        assert!(speed(&kept, 1) < speed(&plain, 1) - 1.0, "{kept} against {plain}");

        // Three flagged bodies that all touch: bodies 0 and 1 both keep their later contact with body
        // 2, so the pair (0, 1) moves neither and is dropped.
        let body = |id: u32, position: [f32; 3], velocity: [f32; 3]| {
            json!({
                "id": id, "position": position, "velocity": velocity, "mass": 1500.0,
                "shape": { "kind": "sphere", "radius": 1.0 }, "single_contact": true,
            })
        };
        let kept = hull_sat_step(&json!({
            "bodies": [
                body(0, [-0.9, 1.0, 0.0], [5.0, 0.0, 0.0]),
                body(1, [0.9, 1.0, 0.0], [-5.0, 0.0, 0.0]),
                body(2, [0.0, 1.0, 1.5], [0.0, 0.0, -5.0]),
            ],
            "retention": rule,
        }))
        .expect("triangle");
        let contacts = kept["contacts"].as_array().expect("contacts");
        assert_eq!(contacts.len(), 2, "{kept}");
        assert!(contacts.iter().all(|c| c["b"] == 2), "{kept}");
        assert_eq!(kept["dropped"].as_array().map(Vec::len), Some(1));
        assert_eq!(kept["dropped"][0]["a"], 0);
        assert_eq!(kept["dropped"][0]["b"], 1);
        assert!(
            kept["dropped"][0]["closing_speed"]
                .as_f64()
                .is_some_and(|v| v > 4.0)
        );

        for bad in [
            json!("last_accepted"),
            json!({"rule": "first"}),
            json!({"rule": "all", "rest_speed": -1.0}),
        ] {
            let err = call(bad, true).expect_err("refused");
            assert_eq!(err_reason(&err), Some("hull_sat_bad_params"));
        }
    }

    #[test]
    fn hull_sat_refuses_bad_params_with_documented_codes() {
        let e = hull_sat_step(&json!({ "bodies": [], "steps": 9999 })).expect_err("steps limit");
        assert_eq!(err_reason(&e), Some("hull_sat_steps_limit"));
        let e = hull_sat_step(&json!({ "bodies": [] })).expect_err("empty bodies");
        assert_eq!(err_reason(&e), Some("hull_sat_bad_params"));
        let e = hull_model_import(&json!({ "parts": [] })).expect_err("empty parts");
        assert_eq!(err_reason(&e), Some("hull_model_empty"));
        let e = hull_model_import(&json!({ "bytes_hex": "dead" })).expect_err("truncated");
        assert_eq!(err_reason(&e), Some("hull_model_bad_bytes"));

        for code in [
            "hull_model_bad_bytes",
            "hull_model_bad_magic",
            "hull_model_empty",
            "hull_sat_bad_params",
            "hull_sat_steps_limit",
        ] {
            assert!(
                crate::discovery::errors_explain(&json!({ "code": code })).is_ok(),
                "errors.explain must know {code}"
            );
        }
        for name in ["physics.hull_model_import", "physics.hull_sat_step"] {
            assert!(crate::schema::method(name).is_some(), "schema for {name}");
            assert!(crate::contract::contract(name).is_some(), "contract for {name}");
        }
    }

    #[test]
    fn hull_sat_step_parameterizes_damage_curve_mass() {
        let make_req = |extra_params: Value| {
            json!({
                "preset": "hover_legacy",
                "params": extra_params,
                "bodies": [
                    {
                        "id": 1,
                        "position": [0.0, 1.0, -1.0],
                        "velocity": [0.0, 0.0, 20.0],
                        "shape": { "kind": "sphere", "radius": 2.0 },
                        "mass": 3000.0,
                        "moving": true,
                        "team": 1
                    },
                    {
                        "id": 2,
                        "position": [0.0, 1.0, 1.0],
                        "velocity": [0.0, 0.0, -20.0],
                        "shape": { "kind": "sphere", "radius": 2.0 },
                        "mass": 3000.0,
                        "moving": true,
                        "team": 2
                    }
                ],
                "steps": 1,
                "integrate": false
            })
        };
        let default_res = hull_sat_step(&make_req(json!({}))).expect("default");
        let striker_res =
            hull_sat_step(&make_req(json!({ "damage_mass_source": "striker" }))).expect("striker");
        let fixed_mass_res = hull_sat_step(&make_req(json!({ "damage_mass": 3000.0 }))).expect("fixed");
        assert_eq!(default_res["damages"][0]["damage"], json!(21.0));
        assert_eq!(striker_res["damages"][0]["damage"], json!(43.0));
        assert_eq!(fixed_mass_res["damages"][0]["damage"], json!(43.0));
    }
}
