// SPDX-License-Identifier: MPL-2.0
//! `detsim.hover_tow_attach`, `detsim.hover_tow_detach`, and `detsim.hover_tow_state`
//! (ADR-15625, `book/agents/hover-tow-carry.md`).
//!
//! Stateless probes. Each call builds a [`HoverSeam`],
//! optionally grapples one hull to another and parents one cargo pose, then steps.
//! Shared parameters (an unused key is ignored, an unknown key is `tow_bad_params`):
//! `hulls`, `steps`, `dt`, `mode`, `floor_y`, `rotation_mode`, `tow`, `carry`,
//! `hold_steps`, `release_steps`, `detach_what`, `kill_slot`, `kill_at`.
//!
//! Error codes: `tow_bad_params`, `tow_bad_input`, `tow_steps_limit`, `tow_mass_gate`,
//! `tow_unknown_slot`, `tow_same_hull`, `tow_already_linked`, `tow_not_linked`, `tow_dead_hull`.

use regia_detsim::hover::host::{
    FlatFloor, FleetHull, FleetInput, HoverBody, HoverHullGeometry, HoverHullShape, HoverRotationMode,
    HoverSeam, HoverTowCarry, TowCarryError, TowEventKind,
};
use regia_detsim::hover::{ClimbTuning, HoverLimits, HoverParams, WorldPhysics};
use regia_detsim::tick::tick_dt;
use regia_phys_core::collide::step::NoStatics;
use regia_phys_core::det_math::Mode;
use regia_phys_core::hash::{Mix, STATE_HASH_TAG, StateHash};
use regia_phys_core::hover::{GrappleParams, GrappleRotation};
use regia_phys_core::linalg::Vec3;
use regia_phys_core::seam::{SeamParams, StandIn};
use regia_phys_core::world::WorldDef;
use serde_json::{Map, Value, json};

use crate::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError};

const MAX_HULLS: usize = 32;
const MAX_STEPS: u64 = 10_000;
const PAGE: &str = "book/agents/hover-tow-carry.md";

const KNOWN: &[&str] = &[
    "hulls",
    "steps",
    "dt",
    "mode",
    "floor_y",
    "rotation_mode",
    "tow",
    "carry",
    "hold_steps",
    "release_steps",
    "detach_what",
    "kill_slot",
    "kill_at",
];

#[derive(Clone, Copy)]
enum CallKind {
    Attach,
    Detach,
    State,
}

struct HullSpec {
    pos: [f32; 3],
    yaw: f32,
    mass_kg: f32,
    velocity: Option<[f32; 3]>,
    input: [f32; 3],
}

struct TowSpec {
    tug: u32,
    target: u32,
    params: GrappleParams,
}

struct CarrySpec {
    carrier: u32,
    offset: Vec3,
    yaw: f32,
}

struct Scene {
    seam: HoverSeam,
    book: HoverTowCarry,
    inputs: Vec<FleetInput>,
    floor_y: f32,
    dt: f32,
    cargo_id: Option<u32>,
    tow: Option<(u32, u32)>,
}

fn tow_err(rpc: i64, code: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(
        rpc,
        code,
        format!("[{code}] {}", message.into()),
        format!("see {PAGE}"),
    )
}

fn with_fields(mut err: RpcError, field: &str, reason: &str) -> RpcError {
    if let Some(Value::Object(data)) = err.data.as_mut() {
        data.insert("field".into(), Value::String(field.into()));
        data.insert("reason".into(), Value::String(reason.into()));
    }
    err
}

fn bad_params(field: &str, reason: &str, message: impl Into<String>) -> RpcError {
    with_fields(tow_err(INVALID_PARAMS, "tow_bad_params", message), field, reason)
}

fn bad_input(message: impl Into<String>) -> RpcError {
    tow_err(INVALID_PARAMS, "tow_bad_input", message)
}

fn steps_limit(field: &str, value: &Value) -> RpcError {
    with_fields(
        tow_err(
            INVALID_PARAMS,
            "tow_steps_limit",
            format!("`{field}` = {value} is outside the accepted whole-number range"),
        ),
        field,
        "out_of_range",
    )
}

fn not_found(code: &str, message: impl Into<String>) -> RpcError {
    tow_err(NOT_FOUND, code, message)
}

fn map_tow(err: TowCarryError) -> RpcError {
    match err {
        TowCarryError::BadParams(field) => {
            bad_params(field, "out_of_range", format!("`{field}` is out of range"))
        }
        TowCarryError::BadInput(field) => bad_input(format!("`{field}` is not finite")),
        TowCarryError::UnknownSlot(slot) => {
            not_found("tow_unknown_slot", format!("slot {slot} is not in the fleet"))
        }
        TowCarryError::SameHull => tow_err(
            INVALID_PARAMS,
            "tow_same_hull",
            "tug and target are the same hull",
        ),
        TowCarryError::AlreadyLinked => tow_err(
            INVALID_PARAMS,
            "tow_already_linked",
            "that tug or target is already in a grapple",
        ),
        TowCarryError::NotLinked => not_found("tow_not_linked", "no matching tow or cargo link"),
        TowCarryError::DeadHull(slot) => not_found("tow_dead_hull", format!("slot {slot} is already dead")),
        TowCarryError::MassGate {
            target_mass_kg,
            mass_limit_kg,
        } => {
            let mut err = tow_err(
                INVALID_PARAMS,
                "tow_mass_gate",
                format!("target mass {target_mass_kg} kg is above the limit {mass_limit_kg} kg"),
            );
            if let Some(Value::Object(data)) = err.data.as_mut() {
                data.insert("event".into(), Value::String("break".into()));
                data.insert("reason".into(), Value::String("mass_gate".into()));
                data.insert("target_mass_kg".into(), json!(target_mass_kg));
                data.insert("mass_limit_kg".into(), json!(mass_limit_kg));
            }
            err
        }
    }
}

fn object<'a>(params: &'a Value, key: &str) -> Result<Option<&'a Map<String, Value>>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(map)) => Ok(Some(map)),
        Some(_) => Err(bad_params(
            key,
            "wrong_type",
            format!("`{key}` must be an object"),
        )),
    }
}

fn finite_f32(value: &Value, what: &str) -> Result<f32, RpcError> {
    let Some(n) = value.as_f64() else {
        return Err(bad_params(
            what,
            "wrong_type",
            format!("`{what}` must be a number"),
        ));
    };
    let x = n as f32;
    if x.is_finite() {
        Ok(x)
    } else {
        Err(bad_input(format!("`{what}` is not a finite f32")))
    }
}

fn opt_f32(map: &Map<String, Value>, key: &str, default: f32) -> Result<f32, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => finite_f32(v, key),
    }
}

fn opt_bool(map: &Map<String, Value>, key: &str, default: bool) -> Result<bool, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(v)) => Ok(*v),
        Some(_) => Err(bad_params(
            key,
            "wrong_type",
            format!("`{key}` must be a boolean"),
        )),
    }
}

fn whole(value: &Value, field: &str, min: u64, max: u64) -> Result<u64, RpcError> {
    let Some(n) = value.as_u64() else {
        return Err(steps_limit(field, value));
    };
    if (min..=max).contains(&n) {
        Ok(n)
    } else {
        Err(steps_limit(field, value))
    }
}

fn opt_u32(map: &Map<String, Value>, key: &str, required: bool) -> Result<Option<u32>, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) if !required => Ok(None),
        None | Some(Value::Null) => Err(bad_params(key, "missing", format!("`{key}` is required"))),
        Some(v) => {
            let Some(n) = v.as_u64().and_then(|n| u32::try_from(n).ok()) else {
                return Err(bad_params(
                    key,
                    "wrong_type",
                    format!("`{key}` must be a whole number"),
                ));
            };
            Ok(Some(n))
        }
    }
}

fn vec3_of(value: &Value, what: &str) -> Result<Vec3, RpcError> {
    let Some(items) = value.as_array().filter(|items| items.len() == 3) else {
        return Err(bad_params(
            what,
            "wrong_type",
            format!("`{what}` must be an array of 3 numbers"),
        ));
    };
    Ok(Vec3::new(
        finite_f32(&items[0], what)?,
        finite_f32(&items[1], what)?,
        finite_f32(&items[2], what)?,
    ))
}

fn opt_vec3(map: &Map<String, Value>, key: &str, default: Vec3) -> Result<Vec3, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => vec3_of(v, key),
    }
}

fn reject_unknown(map: &Map<String, Value>, known: &[&str], prefix: &str) -> Result<(), RpcError> {
    for key in map.keys() {
        if !known.contains(&key.as_str()) {
            let field = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            return Err(bad_params(
                &field,
                "unknown_field",
                format!("`{field}` is not a parameter"),
            ));
        }
    }
    Ok(())
}

fn parse_hulls(params: &Value, floor_y: f32) -> Result<Vec<HullSpec>, RpcError> {
    let Some(items) = params.get("hulls").filter(|v| !v.is_null()) else {
        return Err(bad_input("`hulls` is required and must contain 1 to 32 entries"));
    };
    let Some(items) = items.as_array() else {
        return Err(bad_params("hulls", "wrong_type", "`hulls` must be an array"));
    };
    if items.is_empty() || items.len() > MAX_HULLS {
        return Err(bad_params(
            "hulls",
            "out_of_range",
            format!("`hulls` must contain 1 to {MAX_HULLS} entries"),
        ));
    }
    const HULL_KEYS: &[&str] = &["pos", "yaw", "mass_kg", "input", "velocity"];
    let mut out = Vec::with_capacity(items.len());
    for entry in items {
        let Some(map) = entry.as_object() else {
            return Err(bad_input("each entry of `hulls` must be an object"));
        };
        reject_unknown(map, HULL_KEYS, "hulls")?;
        let pos = map
            .get("pos")
            .filter(|v| !v.is_null())
            .ok_or_else(|| bad_input("each hull needs `pos`"))?;
        let Some(arr) = pos.as_array() else {
            return Err(bad_input("`hulls.pos` must be [x, z] or [x, y, z]"));
        };
        let pos = match arr.len() {
            2 => [
                finite_f32(&arr[0], "hulls.pos")?,
                floor_y,
                finite_f32(&arr[1], "hulls.pos")?,
            ],
            3 => [
                finite_f32(&arr[0], "hulls.pos")?,
                finite_f32(&arr[1], "hulls.pos")?,
                finite_f32(&arr[2], "hulls.pos")?,
            ],
            _ => return Err(bad_input("`hulls.pos` must have 2 or 3 numbers")),
        };
        let mass_kg = match map.get("mass_kg") {
            None | Some(Value::Null) => 1000.0,
            Some(v) => finite_f32(v, "hulls.mass_kg")?,
        };
        if !(mass_kg > 0.0 && mass_kg <= 1.0e8) {
            return Err(bad_params(
                "hulls.mass_kg",
                "out_of_range",
                format!("`hulls.mass_kg` = {mass_kg} must be in (0, 1e8]"),
            ));
        }
        let input = match map.get("input") {
            None | Some(Value::Null) => [0.0; 3],
            Some(v) => {
                let xyz = vec3_of(v, "hulls.input")?;
                [xyz.x, xyz.y, xyz.z]
            }
        };
        let velocity = match map.get("velocity") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let xyz = vec3_of(v, "hulls.velocity")?;
                Some([xyz.x, xyz.y, xyz.z])
            }
        };
        out.push(HullSpec {
            pos,
            yaw: opt_f32(map, "yaw", 0.0)?,
            mass_kg,
            velocity,
            input,
        });
    }
    Ok(out)
}

fn parse_tow(params: &Value) -> Result<Option<TowSpec>, RpcError> {
    let Some(map) = object(params, "tow")? else {
        return Ok(None);
    };
    const KEYS: &[&str] = &[
        "tug",
        "target",
        "mass_limit_kg",
        "offset",
        "anchor_tug",
        "anchor_target",
        "offset_yaw",
        "offset_pitch",
        "offset_roll",
        "correction",
        "break_distance_m",
        "iterations",
        "tug_drives",
        "lock_attitude",
    ];
    reject_unknown(map, KEYS, "tow")?;
    let tug = opt_u32(map, "tug", true)?.unwrap_or(0);
    let target = opt_u32(map, "target", true)?.unwrap_or(0);
    let mass_limit_kg = match map.get("mass_limit_kg").filter(|v| !v.is_null()) {
        None => {
            return Err(bad_params(
                "tow.mass_limit_kg",
                "missing",
                "`tow.mass_limit_kg` is required",
            ));
        }
        Some(v) => finite_f32(v, "tow.mass_limit_kg")?,
    };
    let offset = opt_vec3(map, "offset", Vec3::ZERO)?;
    let mut params = GrappleParams::rigid(offset, mass_limit_kg);
    params.anchor_tug = opt_vec3(map, "anchor_tug", Vec3::ZERO)?;
    params.anchor_target = opt_vec3(map, "anchor_target", Vec3::ZERO)?;
    params.offset_yaw = opt_f32(map, "offset_yaw", 0.0)?;
    params.offset_pitch = opt_f32(map, "offset_pitch", 0.0)?;
    params.offset_roll = opt_f32(map, "offset_roll", 0.0)?;
    params.correction = opt_f32(map, "correction", 1.0)?;
    params.break_distance_m = opt_f32(map, "break_distance_m", 0.0)?;
    params.tug_drives = opt_bool(map, "tug_drives", true)?;
    params.lock_attitude = opt_bool(map, "lock_attitude", false)?;
    if let Some(v) = map.get("iterations").filter(|v| !v.is_null()) {
        let n = whole(v, "tow.iterations", 1, 64)?;
        params.iterations = u32::try_from(n).unwrap_or(64);
    }
    params.rotation = GrappleRotation::YawOnly;
    Ok(Some(TowSpec { tug, target, params }))
}

fn parse_carry(params: &Value) -> Result<Option<CarrySpec>, RpcError> {
    let Some(map) = object(params, "carry")? else {
        return Ok(None);
    };
    const KEYS: &[&str] = &["carrier", "offset", "yaw"];
    reject_unknown(map, KEYS, "carry")?;
    let carrier = opt_u32(map, "carrier", true)?.unwrap_or(0);
    let offset = match map.get("offset").filter(|v| !v.is_null()) {
        None => {
            return Err(bad_params(
                "carry.offset",
                "missing",
                "`carry.offset` is required",
            ));
        }
        Some(v) => vec3_of(v, "carry.offset")?,
    };
    Ok(Some(CarrySpec {
        carrier,
        offset,
        yaw: opt_f32(map, "yaw", 0.0)?,
    }))
}

struct Parsed {
    hulls: Vec<HullSpec>,
    tow: Option<TowSpec>,
    carry: Option<CarrySpec>,
    steps: u64,
    dt: f32,
    mode: Mode,
    floor_y: f32,
    rotation: HoverRotationMode,
    hold_steps: u64,
    release_steps: u64,
    detach_what: &'static str,
    kill_slot: Option<u32>,
    kill_at: u64,
}

fn parse(params: &Value, kind: CallKind) -> Result<Parsed, RpcError> {
    let Some(root) = params.as_object() else {
        return Err(bad_params("params", "wrong_type", "params must be an object"));
    };
    reject_unknown(root, KNOWN, "")?;
    let floor_y = match params.get("floor_y").filter(|v| !v.is_null()) {
        None => 0.0,
        Some(v) => finite_f32(v, "floor_y")?,
    };
    let dt = match params.get("dt").filter(|v| !v.is_null()) {
        None => tick_dt(),
        Some(v) => {
            let d = finite_f32(v, "dt")?;
            if !(d > 0.0 && d <= 0.1) {
                return Err(bad_params(
                    "dt",
                    "out_of_range",
                    format!("`dt` = {d} must be in (0, 0.1]"),
                ));
            }
            d
        }
    };
    let mode = match params.get("mode").filter(|v| !v.is_null()) {
        None => Mode::Strict,
        Some(Value::String(s)) if s == "strict" => Mode::Strict,
        Some(Value::String(s)) if s == "fast" => Mode::Fast,
        Some(_) => {
            return Err(bad_params(
                "mode",
                "out_of_range",
                "`mode` must be \"strict\" or \"fast\"",
            ));
        }
    };
    let rotation = match params.get("rotation_mode").filter(|v| !v.is_null()) {
        None => HoverRotationMode::FullAttitude,
        Some(Value::String(s)) if s == "full_attitude" => HoverRotationMode::FullAttitude,
        Some(Value::String(s)) if s == "yaw_only" => HoverRotationMode::YawOnly,
        Some(_) => {
            return Err(bad_params(
                "rotation_mode",
                "out_of_range",
                "`rotation_mode` must be \"full_attitude\" or \"yaw_only\"",
            ));
        }
    };
    let steps = match kind {
        CallKind::Detach => 0,
        CallKind::Attach | CallKind::State => match params.get("steps").filter(|v| !v.is_null()) {
            None => 1,
            Some(v) => whole(v, "steps", 1, MAX_STEPS)?,
        },
    };
    let hold_steps = if matches!(kind, CallKind::Detach) {
        match params.get("hold_steps").filter(|v| !v.is_null()) {
            None => 1,
            Some(v) => whole(v, "hold_steps", 0, MAX_STEPS)?,
        }
    } else {
        0
    };
    let release_steps = if matches!(kind, CallKind::Detach) {
        match params.get("release_steps").filter(|v| !v.is_null()) {
            None => 1,
            Some(v) => whole(v, "release_steps", 0, MAX_STEPS)?,
        }
    } else {
        0
    };
    let detach_what = if matches!(kind, CallKind::Detach) {
        match params.get("detach_what").filter(|v| !v.is_null()) {
            None => "both",
            Some(Value::String(s)) if s == "tow" || s == "carry" || s == "both" => {
                if s == "tow" {
                    "tow"
                } else if s == "carry" {
                    "carry"
                } else {
                    "both"
                }
            }
            Some(_) => {
                return Err(bad_params(
                    "detach_what",
                    "out_of_range",
                    "`detach_what` must be \"tow\", \"carry\", or \"both\"",
                ));
            }
        }
    } else {
        "both"
    };
    let kill_slot = if matches!(kind, CallKind::State) {
        match params.get("kill_slot").filter(|v| !v.is_null()) {
            None => None,
            Some(v) => {
                let Some(n) = v.as_u64().and_then(|n| u32::try_from(n).ok()) else {
                    return Err(bad_params(
                        "kill_slot",
                        "wrong_type",
                        "`kill_slot` must be a whole number",
                    ));
                };
                Some(n)
            }
        }
    } else {
        None
    };
    let kill_at = if kill_slot.is_some() {
        match params.get("kill_at").filter(|v| !v.is_null()) {
            None => 0,
            Some(v) => {
                let Some(n) = v.as_u64() else {
                    return Err(bad_params(
                        "kill_at",
                        "wrong_type",
                        "`kill_at` must be a whole number",
                    ));
                };
                if n > steps {
                    return Err(bad_params(
                        "kill_at",
                        "out_of_range",
                        format!("`kill_at` = {n} is above `steps` = {steps}"),
                    ));
                }
                n
            }
        }
    } else {
        0
    };
    let hulls = parse_hulls(params, floor_y)?;
    if let Some(slot) = kill_slot
        && (slot as usize) >= hulls.len()
    {
        return Err(not_found(
            "tow_unknown_slot",
            format!("slot {slot} is not in the fleet"),
        ));
    }
    let tow = parse_tow(params)?;
    let carry = parse_carry(params)?;
    if matches!(kind, CallKind::Attach) && tow.is_none() && carry.is_none() {
        return Err(bad_params("tow", "missing", "`tow` or `carry` is required"));
    }
    Ok(Parsed {
        hulls,
        tow,
        carry,
        steps,
        dt,
        mode,
        floor_y,
        rotation,
        hold_steps,
        release_steps,
        detach_what,
        kill_slot,
        kill_at,
    })
}

fn build(parsed: &Parsed) -> Result<Scene, RpcError> {
    let mut types = Vec::with_capacity(parsed.hulls.len());
    for hull in &parsed.hulls {
        let geometry = HoverHullGeometry::from_boxes(&[("body", [0.0, 0.0, 0.0], [1.5, 0.4, 2.0])])
            .map_err(|err| bad_params("hulls", "bad_hull_shape", err.to_string()))?;
        types.push((
            FleetHull::new(HoverParams::DEFAULT_HULL, 2.0, 1.5),
            HoverHullShape {
                geometry,
                mass_kg: hull.mass_kg,
                stand_in: StandIn::Kinematic,
            },
        ));
    }
    let world = WorldDef {
        mode: parsed.mode,
        gravity: Vec3::ZERO,
        enable_sleep: false,
        ..WorldDef::default()
    };
    let mut seam = HoverSeam::new(types, world, SeamParams::default())
        .map_err(|err| bad_params("hulls", err.code(), err.to_string()))?
        .with_rotation_mode(parsed.rotation);
    let mut inputs = Vec::with_capacity(parsed.hulls.len());
    for (index, hull) in parsed.hulls.iter().enumerate() {
        let mut body = HoverBody::at_rest(hull.pos, hull.yaw, &HoverParams::DEFAULT_HULL);
        if let Some(velocity) = hull.velocity {
            body.state.velocity = velocity;
            body.state.vertical_vel = velocity[1];
        }
        let (slot, _) = seam
            .push_hull(body, index as u32)
            .map_err(|err| bad_params("hulls", err.code(), err.to_string()))?;
        inputs.push(FleetInput::new(slot, hull.input));
    }
    let mut book = HoverTowCarry::new();
    let mut tow_pair = None;
    if let Some(spec) = &parsed.tow {
        book.attach_tow(&seam, spec.params, spec.tug, spec.target)
            .map_err(map_tow)?;
        tow_pair = Some((spec.tug, spec.target));
    }
    let mut cargo_id = None;
    if let Some(spec) = &parsed.carry {
        let id = book
            .attach_carry(&seam, spec.carrier, spec.offset, spec.yaw)
            .map_err(map_tow)?;
        cargo_id = Some(id);
    }
    Ok(Scene {
        seam,
        book,
        inputs,
        floor_y: parsed.floor_y,
        dt: parsed.dt,
        cargo_id,
        tow: tow_pair,
    })
}

fn step_n(scene: &mut Scene, n: u64) -> Result<(), RpcError> {
    let floor = FlatFloor(scene.floor_y);
    for _ in 0..n {
        scene.seam.step_all(
            &scene.inputs,
            &floor,
            &NoStatics,
            &WorldPhysics::EARTH,
            &HoverLimits::DEFAULT,
            &ClimbTuning::AIR_TIME,
            scene.dt,
        );
        scene.book.apply(&mut scene.seam, &floor).map_err(map_tow)?;
    }
    Ok(())
}

fn report(scene: &Scene, steps: u64) -> Value {
    let mut mix = Mix::new(STATE_HASH_TAG);
    mix.u64(scene.seam.state_hash());
    mix.u64(scene.book.state_hash());
    let events: Vec<Value> = scene
        .book
        .events()
        .iter()
        .map(|event| {
            json!({
                "kind": match event.kind {
                    TowEventKind::Attach => "attach",
                    TowEventKind::Detach => "detach",
                    TowEventKind::Break => "break",
                },
                "subject": match event.subject {
                    regia_detsim::hover::host::TowSubject::Tow => "tow",
                    regia_detsim::hover::host::TowSubject::Cargo => "cargo",
                },
                "reason": event.reason.map(|reason| reason.code()),
                "a": event.a,
                "b": event.b,
            })
        })
        .collect();
    let links: Vec<Value> = scene
        .book
        .links()
        .iter()
        .map(|link| {
            json!({
                "tug": link.tug,
                "target": link.target,
                "mass_limit_kg": link.params.mass_limit_kg,
                "offset": [link.params.offset_tug.x, link.params.offset_tug.y, link.params.offset_tug.z],
                "correction": link.params.correction,
                "iterations": link.params.iterations,
                "tug_drives": link.params.tug_drives,
                "lock_attitude": link.params.lock_attitude,
            })
        })
        .collect();
    let cargo: Vec<Value> = scene
        .book
        .cargo()
        .iter()
        .map(|record| {
            json!({
                "id": record.id,
                "carrier": record.carrier,
                "attached": record.attached,
                "pos": [record.pos.x, record.pos.y, record.pos.z],
                "yaw": record.yaw,
                "velocity": [record.velocity.x, record.velocity.y, record.velocity.z],
            })
        })
        .collect();
    let hulls: Vec<Value> = (0..scene.seam.fleet().len())
        .map(|slot| {
            let body = scene.seam.fleet().body(slot as u32);
            json!({
                "slot": slot,
                "pos": body.pos,
                "yaw": body.state.yaw,
                "velocity": body.state.velocity,
            })
        })
        .collect();
    json!({
        "steps": steps,
        "mode": match scene.seam.mode() {
            Mode::Strict => "strict",
            Mode::Fast => "fast",
        },
        "state_hash": format!("{:016x}", mix.finish()),
        "seam_hash": format!("{:016x}", scene.seam.state_hash()),
        "tow_hash": format!("{:016x}", scene.book.state_hash()),
        "hulls": hulls,
        "links": links,
        "cargo": cargo,
        "dead": scene.book.dead(),
        "events": events,
    })
}

fn run_attach(parsed: &Parsed) -> Result<Value, RpcError> {
    let mut scene = build(parsed)?;
    step_n(&mut scene, parsed.steps)?;
    Ok(report(&scene, parsed.steps))
}

fn run_detach(parsed: &Parsed) -> Result<Value, RpcError> {
    let mut scene = build(parsed)?;
    step_n(&mut scene, parsed.hold_steps)?;
    let want_tow = parsed.detach_what == "tow" || parsed.detach_what == "both";
    let want_carry = parsed.detach_what == "carry" || parsed.detach_what == "both";
    let mut removed = false;
    if want_tow && let Some((tug, target)) = scene.tow {
        match scene.book.detach_tow(tug, target) {
            Ok(()) => removed = true,
            Err(TowCarryError::NotLinked) => {}
            Err(err) => return Err(map_tow(err)),
        }
    }
    if want_carry && let Some(id) = scene.cargo_id {
        match scene.book.detach_carry(id) {
            Ok(()) => removed = true,
            Err(TowCarryError::NotLinked) => {}
            Err(err) => return Err(map_tow(err)),
        }
    }
    if !removed {
        return Err(not_found("tow_not_linked", "no matching tow or cargo link"));
    }
    step_n(&mut scene, parsed.release_steps)?;
    Ok(report(&scene, parsed.hold_steps + parsed.release_steps))
}

fn run_state(parsed: &Parsed) -> Result<Value, RpcError> {
    let mut scene = build(parsed)?;
    if let Some(slot) = parsed.kill_slot {
        step_n(&mut scene, parsed.kill_at)?;
        scene.book.kill_hull(slot).map_err(map_tow)?;
        if parsed.steps > parsed.kill_at {
            step_n(&mut scene, parsed.steps - parsed.kill_at)?;
        }
    } else {
        step_n(&mut scene, parsed.steps)?;
    }
    Ok(report(&scene, parsed.steps))
}

/// `detsim.hover_tow_attach`: grapple and/or carry, then step `steps` ticks (default 1).
pub(crate) fn hover_tow_attach(params: &Value) -> Result<Value, RpcError> {
    let parsed = parse(params, CallKind::Attach)?;
    run_attach(&parsed)
}

/// `detsim.hover_tow_detach`: hold, release `detach_what`, then step the release.
///
/// `steps` is accepted and ignored. `hold_steps` defaults to 1 and `release_steps` to 1,
/// each in `0..=10000`. A requested kind that is missing is not an error when another
/// requested kind is present. When nothing matches, the code is `tow_not_linked`.
pub(crate) fn hover_tow_detach(params: &Value) -> Result<Value, RpcError> {
    let parsed = parse(params, CallKind::Detach)?;
    run_detach(&parsed)
}

/// `detsim.hover_tow_state`: step, optionally killing `kill_slot` at `kill_at`.
///
/// `kill_at` 0 kills before the first step. `kill_at == steps` kills after the last step.
/// `kill_at > steps` is `tow_bad_params`.
pub(crate) fn hover_tow_state(params: &Value) -> Result<Value, RpcError> {
    let parsed = parse(params, CallKind::State)?;
    run_state(&parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const METHODS: &[&str] = &[
        "detsim.hover_tow_attach",
        "detsim.hover_tow_detach",
        "detsim.hover_tow_state",
    ];

    fn pair() -> Value {
        json!({
            "hulls": [
                {"pos": [0, 0], "mass_kg": 1000},
                {"pos": [0, -6], "mass_kg": 500, "input": [0.0, 0.0, 0.0]}
            ],
            "tow": {"tug": 0, "target": 1, "mass_limit_kg": 2000, "offset": [0, 0, -4]},
            "steps": 2
        })
    }

    #[test]
    fn hover_tow_attach_steps_and_refuses_mass_unknown_and_same_hull() {
        assert_eq!(METHODS.len(), 3);
        let attached = hover_tow_attach(&pair()).expect("attach");
        assert_eq!(attached["links"].as_array().expect("links").len(), 1);
        assert_eq!(attached["state_hash"].as_str().expect("hash").len(), 16);
        assert!(attached["seam_hash"].as_str().is_some());
        assert!(attached["tow_hash"].as_str().is_some());
        assert_eq!(attached["events"][0]["kind"], "attach");

        let mut heavy = pair();
        heavy["hulls"][1]["mass_kg"] = json!(5000);
        let err = hover_tow_attach(&heavy).expect_err("mass gate");
        assert_eq!(err.code, INVALID_PARAMS);
        let data = err.data.expect("data");
        assert_eq!(data["code"], "tow_mass_gate");
        assert_eq!(data["event"], "break");
        assert_eq!(data["reason"], "mass_gate");

        let err = hover_tow_attach(&json!({"hulls": [{"pos": [0, 0]}], "nope": 1})).expect_err("unknown");
        assert_eq!(err.data.expect("data")["code"], "tow_bad_params");

        let err = hover_tow_attach(&json!({
            "hulls": [{"pos": [0, 0], "mass_kg": 1000}, {"pos": [1, 0], "mass_kg": 1000}],
            "tow": {"tug": 0, "target": 0, "mass_limit_kg": 2000}
        }))
        .expect_err("same");
        assert_eq!(err.data.expect("data")["code"], "tow_same_hull");

        let err = hover_tow_attach(&json!({
            "hulls": [{"pos": [0, 0]}],
            "tow": {"tug": 0, "target": 4, "mass_limit_kg": 2000}
        }))
        .expect_err("slot");
        let data = err.data.expect("data");
        assert_eq!(data["code"], "tow_unknown_slot");
        assert_eq!(err.code, NOT_FOUND);

        let mut strict = pair();
        strict["mode"] = json!("strict");
        strict["hulls"][0]["input"] = json!([1.0, 0.0, 0.3]);
        let mut fast = strict.clone();
        fast["mode"] = json!("fast");
        let a = hover_tow_attach(&strict).expect("strict");
        let b = hover_tow_attach(&fast).expect("fast");
        assert_eq!(a["state_hash"], b["state_hash"]);
        assert_eq!(a["seam_hash"], b["seam_hash"]);
        assert_eq!(a["tow_hash"], b["tow_hash"]);
    }

    #[test]
    fn hover_tow_detach_releases_and_state_kill_breaks_the_link() {
        let _ = METHODS;
        let released = hover_tow_detach(&json!({
            "hulls": [
                {"pos": [0, 0], "mass_kg": 1000, "input": [1.0, 0.0, 0.2]},
                {"pos": [0, -8], "mass_kg": 400}
            ],
            "tow": {"tug": 0, "target": 1, "mass_limit_kg": 2000, "offset": [0, 0, -4]},
            "hold_steps": 1,
            "release_steps": 1,
            "detach_what": "tow",
            "steps": 99
        }))
        .expect("detach");
        assert!(released["links"].as_array().expect("links").is_empty());
        assert!(
            released["events"]
                .as_array()
                .expect("events")
                .iter()
                .any(|event| event["kind"] == "detach")
        );

        let err = hover_tow_detach(&json!({
            "hulls": [{"pos": [0, 0], "mass_kg": 1000}],
            "detach_what": "tow"
        }))
        .expect_err("nothing");
        assert_eq!(err.data.expect("data")["code"], "tow_not_linked");

        let killed = hover_tow_state(&json!({
            "hulls": [
                {"pos": [0, 0], "mass_kg": 1000, "input": [1.0, 0.0, 0.0]},
                {"pos": [0, -8], "mass_kg": 400}
            ],
            "tow": {"tug": 0, "target": 1, "mass_limit_kg": 2000, "offset": [0, 0, -4]},
            "carry": {"carrier": 0, "offset": [0, 0, -2]},
            "steps": 4,
            "kill_slot": 0,
            "kill_at": 2
        }))
        .expect("state");
        assert!(killed["links"].as_array().expect("links").is_empty());
        assert_eq!(killed["dead"][0], true);
        assert_eq!(killed["cargo"][0]["attached"], false);
        assert!(
            killed["events"]
                .as_array()
                .expect("events")
                .iter()
                .any(|event| { event["kind"] == "break" && event["reason"] == "carrier_dead" })
        );

        let err = hover_tow_state(&json!({
            "hulls": [{"pos": [0, 0]}],
            "steps": 1,
            "kill_slot": 0,
            "kill_at": 4
        }))
        .expect_err("kill_at");
        assert_eq!(err.data.expect("data")["code"], "tow_bad_params");
    }
}
