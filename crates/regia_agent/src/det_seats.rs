// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol surface of deterministic vehicle seats, troop-carrier boarding/unloading, and
//! pilot ejection (ADR-15582, `book/agents/phys-seats.md`).
//!
//! `detsim.seats_step` runs one [`SeatCarrier`] (optionally paired with a timed hatch
//! [`ModeMachine`], ADR-14258, and articulated seat [`MountSettings`], ADR-14257) on a carrier
//! moving with constant linear and angular velocity for `steps` fixed ticks under a scripted list
//! of timed seat/mode actions, and answers the carrier summary, seat states and world poses,
//! active/landed ejectees, emitted events, the deterministic `state_hash` and an optional per-tick
//! trace. Stateless: nothing is stored.
//!
//! Error codes: `seats_bad_params` (an unknown, missing, wrong-typed or non-finite field, or a
//! configuration/step refusal; `data.field` names the field) and `seats_steps_limit` (`steps`
//! outside `1..=100000`, `trace: true` over `4096` ticks, or more than `256` script actions).

use std::sync::Arc;

use regia_phys_core::float::det_max;
use regia_phys_core::hash::Mix;
use regia_phys_core::linalg::{Quaternion, Transform, Vec3, sqrt};
use regia_phys_core::modes::{
    ModeEvent, ModeMachine, NoHooks as NoModeHooks, PhaseReport, RecordingBody, StateId,
};
use regia_phys_core::mount::{
    Aim, AngleLimit, AxisSettings, MountSettings, NoHooks as NoMountHooks, Stabilization, TargetState,
};
use regia_phys_core::seats::{
    AirControlMode, AirControlParams, AutoUnloadRoles, AutoUnloadRule, AutoUnloadTrigger,
    CarrierDestroyedPolicy, CarrierId, CarrierPose, CarrierSeatConfig, DeliberateEjectEffect,
    DeliberateEjectScope, DestroyedSeatAction, DragRule, EjectFlightParams, EjectInput, EjectOrigin,
    EjectProfile, ExitOrientation, ExitPlacement, FallDamageRule, FlatFloorWorld, HATCH_STATE_OPEN,
    HatchModeParams, ImpactSpeedRule, LandingRule, LandingStopRule, LeaveAltitudeRule, LeaveProfile,
    MAX_SEATS_PER_CARRIER, ModeDriver, ModeGate, NoSeatHooks, OccupantId, OccupiedPolicy, RangeOrigin,
    RangeRule, SeatCarrier, SeatCommand, SeatDef, SeatEvent, SeatPhase, SeatRole, SeatStepInput,
    SteepLandingRule, StepHooks, TeamRule, UpAxis, VelocityInheritance, hatch_mode_def,
};
use regia_phys_core::{DetMath, Mode, PinnedLibm, PortableTrig};
use serde_json::{Map, Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

/// Most ticks one `detsim.seats_step` call may step.
pub const MAX_SEAT_STEPS: u64 = 100_000;
/// Most trace rows one call may answer.
pub const MAX_SEAT_TRACE: u64 = 4_096;
/// Most scripted actions accepted in one call.
pub const MAX_SCRIPT_ACTIONS: usize = 256;

const GUIDE: &str = "see book/agents/phys-seats.md for the fields and their valid ranges";

fn bad(field: &str, message: impl Into<String>) -> RpcError {
    let mut error = RpcError::new(INVALID_PARAMS, "seats_bad_params", message, GUIDE);
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("field".into(), Value::String(field.into()));
    }
    error
}

fn steps_limit(message: impl Into<String>) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "seats_steps_limit",
        message,
        "step 1 to 100000 ticks, at most 4096 with trace: true, and at most 256 script actions; see book/agents/phys-seats.md",
    )
}

fn object<'a>(value: &'a Value, field: &str) -> Result<&'a Map<String, Value>, RpcError> {
    value
        .as_object()
        .ok_or_else(|| bad(field, format!("`{field}` must be an object")))
}

fn path(field: &str, key: &str) -> String {
    if field.is_empty() {
        key.to_string()
    } else {
        format!("{field}.{key}")
    }
}

fn known(map: &Map<String, Value>, field: &str, allowed: &[&str]) -> Result<(), RpcError> {
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            let p = path(field, key);
            return Err(bad(
                &p,
                format!("unknown field `{p}`; known: {}", allowed.join(", ")),
            ));
        }
    }
    Ok(())
}

fn finite(value: &Value, field: &str) -> Result<f32, RpcError> {
    let x = value
        .as_f64()
        .ok_or_else(|| bad(field, format!("`{field}` must be a number")))?;
    let f = x as f32;
    if !f.is_finite() {
        return Err(bad(field, format!("`{field}` must be a finite f32")));
    }
    Ok(f)
}

fn num(map: &Map<String, Value>, field: &str, key: &str, default: f32) -> Result<f32, RpcError> {
    match map.get(key) {
        None => Ok(default),
        Some(v) => finite(v, &path(field, key)),
    }
}

fn opt_num(
    map: &Map<String, Value>,
    field: &str,
    key: &str,
    default: Option<f32>,
) -> Result<Option<f32>, RpcError> {
    match map.get(key) {
        None => Ok(default),
        Some(Value::Null) => Ok(None),
        Some(v) => finite(v, &path(field, key)).map(Some),
    }
}

fn bool_field(map: &Map<String, Value>, field: &str, key: &str, default: bool) -> Result<bool, RpcError> {
    match map.get(key) {
        None => Ok(default),
        Some(v) => v.as_bool().ok_or_else(|| {
            bad(
                &path(field, key),
                format!("`{}` must be a boolean", path(field, key)),
            )
        }),
    }
}

fn u64_field(map: &Map<String, Value>, field: &str, key: &str, default: u64) -> Result<u64, RpcError> {
    match map.get(key) {
        None => Ok(default),
        Some(v) => v.as_u64().ok_or_else(|| {
            bad(
                &path(field, key),
                format!("`{}` must be a non-negative integer", path(field, key)),
            )
        }),
    }
}

fn req_u64(map: &Map<String, Value>, field: &str, key: &str) -> Result<u64, RpcError> {
    let p = path(field, key);
    map.get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| bad(&p, format!("`{p}` must be a non-negative integer")))
}

fn u32_field(map: &Map<String, Value>, field: &str, key: &str, default: u32) -> Result<u32, RpcError> {
    let p = path(field, key);
    let v = u64_field(map, field, key, u64::from(default))?;
    u32::try_from(v).map_err(|_| bad(&p, format!("`{p}` exceeds u32 range")))
}

fn u16_field(map: &Map<String, Value>, field: &str, key: &str, default: u16) -> Result<u16, RpcError> {
    let p = path(field, key);
    let v = u64_field(map, field, key, u64::from(default))?;
    u16::try_from(v).map_err(|_| bad(&p, format!("`{p}` exceeds u16 range")))
}

fn opt_u16(map: &Map<String, Value>, field: &str, key: &str) -> Result<Option<u16>, RpcError> {
    let p = path(field, key);
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let n = v
                .as_u64()
                .ok_or_else(|| bad(&p, format!("`{p}` must be a non-negative integer")))?;
            u16::try_from(n)
                .map(Some)
                .map_err(|_| bad(&p, format!("`{p}` exceeds u16 range")))
        }
    }
}

fn vec3_of(value: &Value, field: &str) -> Result<Vec3, RpcError> {
    let a = value
        .as_array()
        .filter(|a| a.len() == 3)
        .ok_or_else(|| bad(field, format!("`{field}` must be [x, y, z]")))?;
    Ok(Vec3::new(
        finite(&a[0], field)?,
        finite(&a[1], field)?,
        finite(&a[2], field)?,
    ))
}

fn vec3_field(map: &Map<String, Value>, field: &str, key: &str, default: Vec3) -> Result<Vec3, RpcError> {
    match map.get(key) {
        None => Ok(default),
        Some(v) => vec3_of(v, &path(field, key)),
    }
}

fn normalized(q: Quaternion) -> Option<Quaternion> {
    let m = det_max(det_max(q.v.x.abs(), q.v.y.abs()), det_max(q.v.z.abs(), q.s.abs()));
    if m == 0.0 {
        return None;
    }
    let s = q.v.scale(1.0 / m);
    let w = q.s * (1.0 / m);
    let k = 1.0 / sqrt(s.length_squared() + w * w);
    Some(Quaternion::new(s.scale(k), w * k))
}

fn quat_field(map: &Map<String, Value>, field: &str, key: &str) -> Result<Quaternion, RpcError> {
    let p = path(field, key);
    let Some(v) = map.get(key) else {
        return Ok(Quaternion::IDENTITY);
    };
    let a = v
        .as_array()
        .filter(|a| a.len() == 4)
        .ok_or_else(|| bad(&p, format!("`{p}` must be [x, y, z, w]")))?;
    let raw = Quaternion::new(
        Vec3::new(finite(&a[0], &p)?, finite(&a[1], &p)?, finite(&a[2], &p)?),
        finite(&a[3], &p)?,
    );
    normalized(raw).ok_or_else(|| bad(&p, format!("`{p}` must not be the zero quaternion")))
}

fn transform_field(map: &Map<String, Value>, field: &str, key: &str) -> Result<Transform, RpcError> {
    let p = path(field, key);
    let Some(v) = map.get(key) else {
        return Ok(Transform::IDENTITY);
    };
    let m = object(v, &p)?;
    known(m, &p, &["position", "rotation"])?;
    Ok(Transform::new(
        vec3_field(m, &p, "position", Vec3::ZERO)?,
        quat_field(m, &p, "rotation")?,
    ))
}

fn word<'a>(value: &'a Value, field: &str, allowed: &[&str]) -> Result<&'a str, RpcError> {
    match value.as_str() {
        Some(s) if allowed.contains(&s) => Ok(s),
        _ => Err(bad(
            field,
            format!("`{field}` must be one of: {}", allowed.join(", ")),
        )),
    }
}

fn parse_role(value: &Value, field: &str) -> Result<SeatRole, RpcError> {
    if let Some(s) = value.as_str() {
        return match s {
            "pilot" => Ok(SeatRole::Pilot),
            "gunner" => Ok(SeatRole::Gunner),
            "passenger" => Ok(SeatRole::Passenger),
            "commander" => Ok(SeatRole::Commander),
            _ => Err(bad(
                field,
                format!("`{field}` must be pilot, gunner, passenger, commander or {{ custom }}"),
            )),
        };
    }
    if let Some(m) = value.as_object() {
        known(m, field, &["custom"])?;
        let id = u16_field(m, field, "custom", 0)?;
        return Ok(SeatRole::Custom(id));
    }
    Err(bad(
        field,
        format!("`{field}` must be pilot, gunner, passenger, commander or {{ custom }}"),
    ))
}

fn role_str(role: SeatRole) -> Value {
    match role {
        SeatRole::Pilot => json!("pilot"),
        SeatRole::Gunner => json!("gunner"),
        SeatRole::Passenger => json!("passenger"),
        SeatRole::Commander => json!("commander"),
        SeatRole::Custom(k) => json!({ "custom": k }),
    }
}

fn parse_up_axis(value: &Value, field: &str) -> Result<UpAxis, RpcError> {
    match word(value, field, &["carrier_up", "world_up", "seat_up"])? {
        "carrier_up" => Ok(UpAxis::CarrierUp),
        "world_up" => Ok(UpAxis::WorldUp),
        _ => Ok(UpAxis::SeatUp),
    }
}

fn parse_orientation(value: &Value, field: &str) -> Result<ExitOrientation, RpcError> {
    match word(
        value,
        field,
        &["match_carrier", "upright_from_carrier_forward", "match_seat"],
    )? {
        "match_carrier" => Ok(ExitOrientation::MatchCarrier),
        "upright_from_carrier_forward" => Ok(ExitOrientation::UprightFromCarrierForward),
        _ => Ok(ExitOrientation::MatchSeat),
    }
}

fn parse_velocity_inheritance(value: &Value, field: &str) -> Result<VelocityInheritance, RpcError> {
    if let Some(s) = value.as_str() {
        return match s {
            "none" => Ok(VelocityInheritance::None),
            "carrier_linear" => Ok(VelocityInheritance::CarrierLinear),
            "rigid_point" => Ok(VelocityInheritance::RigidPoint),
            _ => Err(bad(
                field,
                format!("`{field}` must be none, carrier_linear, rigid_point or {{ factor }}"),
            )),
        };
    }
    let m = object(value, field)?;
    known(m, field, &["factor"])?;
    let factor = num(m, field, "factor", 1.0)?;
    Ok(VelocityInheritance::ScaledLinear { factor })
}

fn parse_mount(value: &Value, field: &str) -> Result<MountSettings, RpcError> {
    let m = object(value, field)?;
    known(
        m,
        field,
        &[
            "yaw_max_rate",
            "yaw_max_accel",
            "pitch_min",
            "pitch_max",
            "pitch_max_rate",
            "stabilization",
            "muzzle_offset",
        ],
    )?;
    let yaw = AxisSettings {
        max_rate: opt_num(m, field, "yaw_max_rate", Some(2.0))?,
        max_accel: opt_num(m, field, "yaw_max_accel", Some(6.0))?,
        ..Default::default()
    };
    let pitch_min = num(m, field, "pitch_min", -0.2)?;
    let pitch_max = num(m, field, "pitch_max", 1.0)?;
    let pitch = AxisSettings {
        limit: AngleLimit::Asymmetric {
            min: pitch_min,
            max: pitch_max,
        },
        max_rate: opt_num(m, field, "pitch_max_rate", Some(1.5))?,
        ..Default::default()
    };
    let stabilization = match m.get("stabilization") {
        None => Stabilization::Parent,
        Some(v) => match word(v, &path(field, "stabilization"), &["parent", "world"])? {
            "parent" => Stabilization::Parent,
            _ => Stabilization::World,
        },
    };
    let muzzle_offset = vec3_field(m, field, "muzzle_offset", Vec3::new(0.0, 0.0, -2.0))?;
    let settings = MountSettings {
        yaw,
        pitch,
        stabilization,
        muzzle_offset,
        ..Default::default()
    };
    settings
        .validate()
        .map_err(|e| bad(&path(field, e.field), e.problem))?;
    Ok(settings)
}

fn parse_aim(value: &Value, field: &str) -> Result<Aim, RpcError> {
    if let Some(s) = value.as_str() {
        return match s {
            "hold" => Ok(Aim::Hold),
            _ => Err(bad(
                field,
                format!("`{field}` must be \"hold\", {{ yaw, pitch }} or {{ point }}"),
            )),
        };
    }
    let m = object(value, field)?;
    if m.contains_key("point") {
        known(m, field, &["point", "velocity", "acceleration"])?;
        return Ok(Aim::Point(TargetState {
            position: vec3_field(m, field, "point", Vec3::ZERO)?,
            velocity: vec3_field(m, field, "velocity", Vec3::ZERO)?,
            acceleration: vec3_field(m, field, "acceleration", Vec3::ZERO)?,
        }));
    }
    known(m, field, &["yaw", "pitch"])?;
    Ok(Aim::Angles {
        yaw: num(m, field, "yaw", 0.0)?,
        pitch: num(m, field, "pitch", 0.0)?,
    })
}

fn parse_destroyed_action(value: &Value, field: &str) -> Result<DestroyedSeatAction, RpcError> {
    match word(value, field, &["eject", "leave", "kill"])? {
        "eject" => Ok(DestroyedSeatAction::Eject),
        "leave" => Ok(DestroyedSeatAction::Leave),
        _ => Ok(DestroyedSeatAction::Kill),
    }
}

struct ParsedConfig {
    carrier: CarrierSeatConfig,
    hatch: Option<HatchModeParams>,
}

fn parse_config(params: &Map<String, Value>) -> Result<ParsedConfig, RpcError> {
    let Some(val) = params.get("config") else {
        return Ok(ParsedConfig {
            carrier: CarrierSeatConfig::troop_carrier(4),
            hatch: None,
        });
    };
    let field = "config";
    let m = object(val, field)?;
    known(
        m,
        field,
        &[
            "seats",
            "passenger_count",
            "carrier_radius",
            "enter_range",
            "team_rule",
            "occupied_policy",
            "deliberate_eject_effect",
            "destroyed_policy",
            "hatch_mode",
            "leave_profile",
            "eject_profile",
            "eject_flight",
        ],
    )?;

    let mut cfg = if let Some(pc) = m.get("passenger_count") {
        let p = path(field, "passenger_count");
        let n = pc
            .as_u64()
            .ok_or_else(|| bad(&p, "`config.passenger_count` must be a non-negative integer"))?;
        let n = u16::try_from(n).map_err(|_| bad(&p, "`config.passenger_count` exceeds u16"))?;
        CarrierSeatConfig::troop_carrier(n)
    } else {
        CarrierSeatConfig::troop_carrier(4)
    };

    if let Some(seats_val) = m.get("seats") {
        let p = path(field, "seats");
        let arr = seats_val
            .as_array()
            .ok_or_else(|| bad(&p, "`config.seats` must be an array"))?;
        if arr.is_empty() || arr.len() > MAX_SEATS_PER_CARRIER {
            return Err(bad(
                &p,
                format!("`config.seats` must have 1..={MAX_SEATS_PER_CARRIER} entries"),
            ));
        }
        let mut seats = Vec::with_capacity(arr.len());
        for (i, item) in arr.iter().enumerate() {
            let sf = format!("config.seats[{i}]");
            let sm = object(item, &sf)?;
            known(
                sm,
                &sf,
                &[
                    "role",
                    "local_frame",
                    "mount",
                    "board_ticks",
                    "leave_ticks",
                    "occupant_mass",
                    "enabled",
                    "can_switch_from",
                    "can_switch_to",
                ],
            )?;
            let mut def = SeatDef::default();
            if let Some(rv) = sm.get("role") {
                def.role = parse_role(rv, &path(&sf, "role"))?;
            }
            def.local_frame = transform_field(sm, &sf, "local_frame")?;
            if let Some(mv) = sm.get("mount")
                && !mv.is_null()
            {
                def.mount = Some(parse_mount(mv, &path(&sf, "mount"))?);
            }
            def.board_ticks = u32_field(sm, &sf, "board_ticks", 0)?;
            def.leave_ticks = u32_field(sm, &sf, "leave_ticks", 0)?;
            def.default_occupant_mass = num(sm, &sf, "occupant_mass", def.default_occupant_mass)?;
            def.enabled = bool_field(sm, &sf, "enabled", true)?;
            def.can_switch_from = bool_field(sm, &sf, "can_switch_from", true)?;
            def.can_switch_to = bool_field(sm, &sf, "can_switch_to", true)?;
            seats.push(def);
        }
        cfg.seats = seats;
    }

    cfg.carrier_radius = num(m, field, "carrier_radius", cfg.carrier_radius)?;

    if let Some(rv) = m.get("enter_range") {
        let p = path(field, "enter_range");
        if rv.as_str() == Some("unlimited") {
            cfg.default_range = RangeRule::Unlimited;
        } else {
            let dist = finite(rv, &p)?;
            cfg.default_range = RangeRule::Within {
                distance: dist,
                add_carrier_radius: true,
                origin: RangeOrigin::Carrier,
            };
        }
    }

    if let Some(tv) = m.get("team_rule") {
        let p = path(field, "team_rule");
        cfg.team_rule = match word(tv, &p, &["any", "same_or_neutral", "same_as_carrier_only"])? {
            "any" => TeamRule::Any,
            "same_or_neutral" => TeamRule::SameOrNeutral,
            _ => TeamRule::SameAsCarrierOnly,
        };
    }

    if let Some(ov) = m.get("occupied_policy") {
        let p = path(field, "occupied_policy");
        cfg.occupied_policy = match word(ov, &p, &["refuse", "displace_eject", "displace_leave"])? {
            "refuse" => OccupiedPolicy::Refuse,
            "displace_eject" => OccupiedPolicy::DisplaceEject,
            _ => OccupiedPolicy::DisplaceLeave,
        };
    }

    if let Some(dv) = m.get("deliberate_eject_effect") {
        let p = path(field, "deliberate_eject_effect");
        cfg.deliberate_eject_effect = match word(
            dv,
            &p,
            &[
                "keep_carrier",
                "destroy_on_any_seat",
                "destroy_on_pilot_seat",
                "destroy_on_last_occupant",
            ],
        )? {
            "keep_carrier" => DeliberateEjectEffect::KeepCarrier,
            "destroy_on_any_seat" => DeliberateEjectEffect::DestroyCarrier {
                scope: DeliberateEjectScope::AnySeat,
            },
            "destroy_on_pilot_seat" => DeliberateEjectEffect::DestroyCarrier {
                scope: DeliberateEjectScope::PilotSeat,
            },
            _ => DeliberateEjectEffect::DestroyCarrier {
                scope: DeliberateEjectScope::LastOccupant,
            },
        };
    }

    if let Some(dp) = m.get("destroyed_policy") {
        let p = path(field, "destroyed_policy");
        if let Some(s) = dp.as_str() {
            cfg.destroyed_policy = match s {
                "eject_all" => CarrierDestroyedPolicy::EjectAll,
                "kill_all" => CarrierDestroyedPolicy::KillAll,
                _ => {
                    return Err(bad(
                        &p,
                        "`config.destroyed_policy` must be eject_all, kill_all or { pilot, gunner, passenger, commander, custom }",
                    ));
                }
            };
        } else {
            let dm = object(dp, &p)?;
            known(dm, &p, &["pilot", "gunner", "passenger", "commander", "custom"])?;
            let read_act = |k: &str| -> Result<DestroyedSeatAction, RpcError> {
                match dm.get(k) {
                    None => Ok(DestroyedSeatAction::Eject),
                    Some(v) => parse_destroyed_action(v, &path(&p, k)),
                }
            };
            cfg.destroyed_policy = CarrierDestroyedPolicy::ByRole {
                pilot: read_act("pilot")?,
                gunner: read_act("gunner")?,
                passenger: read_act("passenger")?,
                commander: read_act("commander")?,
                custom: read_act("custom")?,
            };
        }
    }

    let mut hatch = None;
    if let Some(hv) = m.get("hatch_mode")
        && !hv.is_null()
    {
        let p = path(field, "hatch_mode");
        let hm = object(hv, &p)?;
        known(
            hm,
            &p,
            &[
                "open_ticks",
                "close_ticks",
                "start_open",
                "gate_board",
                "gate_leave",
                "auto_unload_passengers",
            ],
        )?;
        let hp = HatchModeParams {
            open_ticks: u32_field(hm, &p, "open_ticks", 20)?,
            close_ticks: u32_field(hm, &p, "close_ticks", 15)?,
            start_open: bool_field(hm, &p, "start_open", false)?,
            ..Default::default()
        };
        if bool_field(hm, &p, "gate_board", true)? {
            cfg.board_gate = ModeGate::SettledIn(vec![HATCH_STATE_OPEN]);
        }
        if bool_field(hm, &p, "gate_leave", true)? {
            cfg.leave_gate = ModeGate::SettledIn(vec![HATCH_STATE_OPEN]);
        }
        if bool_field(hm, &p, "auto_unload_passengers", false)? {
            cfg.auto_unload = Some(AutoUnloadRule {
                state: HATCH_STATE_OPEN,
                roles: AutoUnloadRoles::PassengersOnly,
                trigger: AutoUnloadTrigger::OnEnterEvent,
            });
        }
        hatch = Some(hp);
    }

    if let Some(lv) = m.get("leave_profile") {
        cfg.default_leave = parse_leave_profile(lv, &path(field, "leave_profile"))?;
    }
    if let Some(ev) = m.get("eject_profile") {
        cfg.default_eject = parse_eject_profile(ev, &path(field, "eject_profile"))?;
    }
    if let Some(fv) = m.get("eject_flight") {
        cfg.eject_flight = parse_eject_flight(fv, &path(field, "eject_flight"))?;
    }

    cfg.validate()
        .map_err(|e| bad(&path(field, e.field), e.problem))?;
    Ok(ParsedConfig { carrier: cfg, hatch })
}

fn parse_leave_profile(value: &Value, field: &str) -> Result<LeaveProfile, RpcError> {
    let m = object(value, field)?;
    known(
        m,
        field,
        &[
            "behind_offset",
            "spacing",
            "up_offset",
            "orientation",
            "inherit_velocity",
            "pop_up_speed",
            "forward_speed",
            "max_altitude_eject",
            "snap_to_floor",
            "constrain_roof",
        ],
    )?;
    let mut p = LeaveProfile::default();
    let behind = num(m, field, "behind_offset", 1.5)?;
    let spacing = num(m, field, "spacing", 1.8)?;
    let up = num(m, field, "up_offset", 0.0)?;
    p.placement = ExitPlacement::FormationRow {
        behind_offset: behind,
        spacing,
        up_offset: up,
    };
    if let Some(v) = m.get("orientation") {
        p.orientation = parse_orientation(v, &path(field, "orientation"))?;
    }
    if let Some(v) = m.get("inherit_velocity") {
        p.inherit_velocity = parse_velocity_inheritance(v, &path(field, "inherit_velocity"))?;
    }
    p.pop_up_speed = num(m, field, "pop_up_speed", 0.0)?;
    p.forward_speed = num(m, field, "forward_speed", 0.0)?;
    if let Some(max_h) = opt_num(m, field, "max_altitude_eject", None)? {
        p.altitude_rule = LeaveAltitudeRule::ConvertToEjectAbove { max_height: max_h };
    }
    p.snap_to_floor = bool_field(m, field, "snap_to_floor", true)?;
    p.constrain_roof = bool_field(m, field, "constrain_roof", true)?;
    Ok(p)
}

fn parse_eject_profile(value: &Value, field: &str) -> Result<EjectProfile, RpcError> {
    let m = object(value, field)?;
    known(
        m,
        field,
        &[
            "origin",
            "up_offset",
            "up_axis",
            "launch_axis",
            "up_speed",
            "forward_speed",
            "lateral_speed",
            "inherit_velocity",
            "orientation",
            "constrain_roof",
        ],
    )?;
    let mut p = EjectProfile::default();
    let up_offset = num(m, field, "up_offset", 1.2)?;
    let up_axis = match m.get("up_axis") {
        None => UpAxis::CarrierUp,
        Some(v) => parse_up_axis(v, &path(field, "up_axis"))?,
    };
    if let Some(ov) = m.get("origin") {
        let op = path(field, "origin");
        p.origin = match word(ov, &op, &["seat_anchor", "carrier_origin"])? {
            "seat_anchor" => EjectOrigin::SeatAnchor { up_offset, up_axis },
            _ => EjectOrigin::CarrierOrigin { up_offset, up_axis },
        };
    } else {
        p.origin = EjectOrigin::SeatAnchor { up_offset, up_axis };
    }
    if let Some(v) = m.get("launch_axis") {
        p.launch_axis = parse_up_axis(v, &path(field, "launch_axis"))?;
    }
    p.up_speed = num(m, field, "up_speed", p.up_speed)?;
    p.forward_speed = num(m, field, "forward_speed", 0.0)?;
    p.lateral_speed = num(m, field, "lateral_speed", 0.0)?;
    if let Some(v) = m.get("inherit_velocity") {
        p.inherit_velocity = parse_velocity_inheritance(v, &path(field, "inherit_velocity"))?;
    }
    if let Some(v) = m.get("orientation") {
        p.orientation = parse_orientation(v, &path(field, "orientation"))?;
    }
    p.constrain_roof = bool_field(m, field, "constrain_roof", true)?;
    Ok(p)
}

fn parse_eject_flight(value: &Value, field: &str) -> Result<EjectFlightParams, RpcError> {
    let m = object(value, field)?;
    known(
        m,
        field,
        &["gravity", "drag", "air_control", "constrain_roof", "landing"],
    )?;
    let default_gravity = EjectFlightParams::default().gravity;
    let mut p = EjectFlightParams {
        gravity: vec3_field(m, field, "gravity", default_gravity)?,
        ..Default::default()
    };
    if let Some(dv) = m.get("drag") {
        let dp = path(field, "drag");
        if dv.as_str() == Some("none") {
            p.drag = DragRule::None;
        } else {
            let dm = object(dv, &dp)?;
            if dm.contains_key("terminal_speed") {
                known(dm, &dp, &["terminal_speed", "gravity_mag"])?;
                p.drag = DragRule::QuadraticTerminalY {
                    terminal_speed: num(dm, &dp, "terminal_speed", 12.0)?,
                    gravity_mag: num(dm, &dp, "gravity_mag", 9.81)?,
                };
            } else {
                known(dm, &dp, &["coefficient"])?;
                p.drag = DragRule::Linear {
                    coefficient: num(dm, &dp, "coefficient", 0.0)?,
                };
            }
        }
    }
    if let Some(av) = m.get("air_control") {
        let ap = path(field, "air_control");
        let am = object(av, &ap)?;
        known(
            am,
            &ap,
            &[
                "enabled",
                "max_control_rise_speed",
                "forward_speed",
                "side_speed",
                "air_accel",
                "mode",
            ],
        )?;
        p.air_control = AirControlParams {
            enabled: bool_field(am, &ap, "enabled", true)?,
            max_control_rise_speed: num(am, &ap, "max_control_rise_speed", 15.0)?,
            forward_speed: num(am, &ap, "forward_speed", 16.0)?,
            side_speed: num(am, &ap, "side_speed", 8.0)?,
            air_accel: num(am, &ap, "air_accel", 12.0)?,
            mode: match am.get("mode") {
                None => AirControlMode::AccelCapped,
                Some(v) => match word(v, &path(&ap, "mode"), &["accel_capped", "linear_blend"])? {
                    "accel_capped" => AirControlMode::AccelCapped,
                    _ => AirControlMode::LinearBlend,
                },
            },
            ..Default::default()
        };
    }
    p.constrain_roof = bool_field(m, field, "constrain_roof", true)?;
    if let Some(lv) = m.get("landing") {
        let lp = path(field, "landing");
        let lm = object(lv, &lp)?;
        known(
            lm,
            &lp,
            &[
                "min_airborne_ticks",
                "max_landing_vy",
                "ground_snap_gap",
                "min_normal_y",
                "steep_rule",
                "impact_speed_rule",
                "fall_damage",
                "stop_rule",
            ],
        )?;
        let mut lr = LandingRule {
            min_airborne_ticks: u32_field(lm, &lp, "min_airborne_ticks", 1)?,
            max_landing_vy: num(lm, &lp, "max_landing_vy", 0.0)?,
            ground_snap_gap: num(lm, &lp, "ground_snap_gap", 0.05)?,
            min_normal_y: num(lm, &lp, "min_normal_y", 0.4)?,
            ..Default::default()
        };
        if let Some(v) = lm.get("steep_rule") {
            lr.steep_rule = match word(v, &path(&lp, "steep_rule"), &["slide", "land"])? {
                "slide" => SteepLandingRule::Slide,
                _ => SteepLandingRule::Land,
            };
        }
        if let Some(v) = lm.get("impact_speed_rule") {
            lr.impact_speed_rule = match word(
                v,
                &path(&lp, "impact_speed_rule"),
                &["downward_y", "along_normal", "total_speed"],
            )? {
                "downward_y" => ImpactSpeedRule::DownwardY,
                "along_normal" => ImpactSpeedRule::AlongNormal,
                _ => ImpactSpeedRule::TotalSpeed,
            };
        }
        if let Some(fv) = lm.get("fall_damage") {
            let fp = path(&lp, "fall_damage");
            if fv.as_str() == Some("none") {
                lr.fall_damage = FallDamageRule::None;
            } else {
                let fm = object(fv, &fp)?;
                if fm.contains_key("scale") {
                    known(
                        fm,
                        &fp,
                        &[
                            "safe_speed",
                            "min_effective_speed",
                            "scale",
                            "round_floor",
                            "post_multiplier",
                        ],
                    )?;
                    lr.fall_damage = FallDamageRule::Quadratic {
                        safe_speed: num(fm, &fp, "safe_speed", 5.0)?,
                        min_effective_speed: num(fm, &fp, "min_effective_speed", 0.0)?,
                        scale: num(fm, &fp, "scale", 0.5)?,
                        round_floor: bool_field(fm, &fp, "round_floor", true)?,
                        post_multiplier: num(fm, &fp, "post_multiplier", 1.0)?,
                    };
                } else {
                    known(fm, &fp, &["safe_speed", "damage_per_mps"])?;
                    lr.fall_damage = FallDamageRule::Linear {
                        safe_speed: num(fm, &fp, "safe_speed", 10.0)?,
                        damage_per_mps: num(fm, &fp, "damage_per_mps", 4.0)?,
                    };
                }
            }
        }
        if let Some(sv) = lm.get("stop_rule") {
            let sp = path(&lp, "stop_rule");
            if let Some(s) = sv.as_str() {
                lr.stop_rule = match s {
                    "stop_vertical" => LandingStopRule::StopVertical,
                    "stop_all" => LandingStopRule::StopAll,
                    _ => {
                        return Err(bad(
                            &sp,
                            "`stop_rule` must be stop_vertical, stop_all or { damp_factor }",
                        ));
                    }
                };
            } else {
                let sm = object(sv, &sp)?;
                known(sm, &sp, &["damp_factor"])?;
                lr.stop_rule = LandingStopRule::DampHorizontal {
                    factor: num(sm, &sp, "damp_factor", 0.5)?,
                };
            }
        }
        p.landing = lr;
    }
    Ok(p)
}

enum ScriptAction {
    Seat(SeatCommand),
    ModeRequest(StateId),
    MountAim { seat: u16, aim: Aim },
    EjectControl { occupant: OccupantId, input: EjectInput },
}

struct TimedAction {
    at_tick: u64,
    action: ScriptAction,
}

fn parse_script(params: &Map<String, Value>) -> Result<Vec<TimedAction>, RpcError> {
    let Some(sv) = params.get("script") else {
        return Ok(Vec::new());
    };
    let arr = sv
        .as_array()
        .ok_or_else(|| bad("script", "`script` must be an array"))?;
    if arr.len() > MAX_SCRIPT_ACTIONS {
        return Err(steps_limit(format!(
            "`script` has {} actions; maximum is {MAX_SCRIPT_ACTIONS}",
            arr.len()
        )));
    }
    let mut out = Vec::with_capacity(arr.len());
    for (i, item) in arr.iter().enumerate() {
        let field = format!("script[{i}]");
        let m = object(item, &field)?;
        let at_tick = u64_field(m, &field, "at_tick", 0)?;
        let act_val = m
            .get("action")
            .ok_or_else(|| bad(&path(&field, "action"), "missing `action`"))?;
        let act_name = word(
            act_val,
            &path(&field, "action"),
            &[
                "board",
                "leave",
                "switch_seat",
                "eject",
                "eject_seat",
                "eject_all",
                "unload_all",
                "kill_occupant",
                "destroy_carrier",
                "set_seat_enabled",
                "clear_landed",
                "mode_request",
                "mount_aim",
                "eject_control",
            ],
        )?;
        let action = match act_name {
            "board" => {
                known(
                    m,
                    &field,
                    &[
                        "at_tick",
                        "action",
                        "occupant",
                        "team",
                        "role_bits",
                        "mass",
                        "position",
                        "seat",
                        "role",
                        "allow_displace",
                    ],
                )?;
                let preferred_role = match m.get("role") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(parse_role(v, &path(&field, "role"))?),
                };
                ScriptAction::Seat(SeatCommand::Board {
                    occupant: OccupantId(req_u64(m, &field, "occupant")?),
                    team: u16_field(m, &field, "team", 1)?,
                    role_bits: u32_field(m, &field, "role_bits", u32::MAX)?,
                    mass: num(m, &field, "mass", 0.0)?,
                    position: vec3_field(m, &field, "position", Vec3::ZERO)?,
                    preferred_seat: opt_u16(m, &field, "seat")?,
                    preferred_role,
                    allow_displace: bool_field(m, &field, "allow_displace", false)?,
                })
            }
            "leave" => {
                known(m, &field, &["at_tick", "action", "occupant"])?;
                ScriptAction::Seat(SeatCommand::Leave {
                    occupant: OccupantId(req_u64(m, &field, "occupant")?),
                })
            }
            "switch_seat" => {
                known(m, &field, &["at_tick", "action", "occupant", "target_seat"])?;
                let target_seat = u16::try_from(req_u64(m, &field, "target_seat")?)
                    .map_err(|_| bad(&path(&field, "target_seat"), "target_seat exceeds u16"))?;
                ScriptAction::Seat(SeatCommand::SwitchSeat {
                    occupant: OccupantId(req_u64(m, &field, "occupant")?),
                    target_seat,
                })
            }
            "eject" => {
                known(m, &field, &["at_tick", "action", "occupant", "deliberate"])?;
                ScriptAction::Seat(SeatCommand::EjectOccupant {
                    occupant: OccupantId(req_u64(m, &field, "occupant")?),
                    deliberate: bool_field(m, &field, "deliberate", true)?,
                })
            }
            "eject_seat" => {
                known(m, &field, &["at_tick", "action", "seat", "deliberate"])?;
                let seat = u16::try_from(req_u64(m, &field, "seat")?)
                    .map_err(|_| bad(&path(&field, "seat"), "seat exceeds u16"))?;
                ScriptAction::Seat(SeatCommand::EjectSeat {
                    seat,
                    deliberate: bool_field(m, &field, "deliberate", true)?,
                })
            }
            "eject_all" => {
                known(m, &field, &["at_tick", "action", "deliberate"])?;
                ScriptAction::Seat(SeatCommand::EjectAll {
                    deliberate: bool_field(m, &field, "deliberate", true)?,
                })
            }
            "unload_all" => {
                known(m, &field, &["at_tick", "action", "passengers_only"])?;
                let roles = if bool_field(m, &field, "passengers_only", true)? {
                    AutoUnloadRoles::PassengersOnly
                } else {
                    AutoUnloadRoles::All
                };
                ScriptAction::Seat(SeatCommand::UnloadAll { roles })
            }
            "kill_occupant" => {
                known(m, &field, &["at_tick", "action", "occupant"])?;
                ScriptAction::Seat(SeatCommand::KillOccupant {
                    occupant: OccupantId(req_u64(m, &field, "occupant")?),
                })
            }
            "destroy_carrier" => {
                known(m, &field, &["at_tick", "action"])?;
                ScriptAction::Seat(SeatCommand::DestroyCarrier)
            }
            "set_seat_enabled" => {
                known(m, &field, &["at_tick", "action", "seat", "enabled"])?;
                let seat = u16::try_from(req_u64(m, &field, "seat")?)
                    .map_err(|_| bad(&path(&field, "seat"), "seat exceeds u16"))?;
                ScriptAction::Seat(SeatCommand::SetSeatEnabled {
                    seat,
                    enabled: bool_field(m, &field, "enabled", true)?,
                })
            }
            "clear_landed" => {
                known(m, &field, &["at_tick", "action"])?;
                ScriptAction::Seat(SeatCommand::ClearLandedEjectees)
            }
            "mode_request" => {
                known(m, &field, &["at_tick", "action", "state"])?;
                let st = u16::try_from(req_u64(m, &field, "state")?)
                    .map_err(|_| bad(&path(&field, "state"), "state exceeds u16"))?;
                ScriptAction::ModeRequest(StateId(st))
            }
            "mount_aim" => {
                known(m, &field, &["at_tick", "action", "seat", "aim"])?;
                let seat = u16::try_from(req_u64(m, &field, "seat")?)
                    .map_err(|_| bad(&path(&field, "seat"), "seat exceeds u16"))?;
                let aim_v = m
                    .get("aim")
                    .ok_or_else(|| bad(&path(&field, "aim"), "missing `aim`"))?;
                ScriptAction::MountAim {
                    seat,
                    aim: parse_aim(aim_v, &path(&field, "aim"))?,
                }
            }
            _ => {
                known(
                    m,
                    &field,
                    &[
                        "at_tick",
                        "action",
                        "occupant",
                        "wish_forward",
                        "wish_right",
                        "heading_yaw",
                    ],
                )?;
                ScriptAction::EjectControl {
                    occupant: OccupantId(req_u64(m, &field, "occupant")?),
                    input: EjectInput {
                        wish_forward: num(m, &field, "wish_forward", 0.0)?,
                        wish_right: num(m, &field, "wish_right", 0.0)?,
                        heading_yaw: opt_num(m, &field, "heading_yaw", None)?,
                    },
                }
            }
        };
        out.push(TimedAction { at_tick, action });
    }
    Ok(out)
}

fn vec3_json(v: Vec3) -> Value {
    json!([v.x, v.y, v.z])
}

fn quat_json(q: Quaternion) -> Value {
    json!([q.v.x, q.v.y, q.v.z, q.s])
}

fn transform_json(t: Transform) -> Value {
    let fwd = t.q.rotate(Vec3::new(0.0, 0.0, -1.0));
    json!({
        "position": vec3_json(t.p),
        "rotation": quat_json(t.q),
        "forward": vec3_json(fwd),
    })
}

fn event_json(tick: u64, ev: &SeatEvent) -> Value {
    match *ev {
        SeatEvent::BoardStarted {
            seat,
            occupant,
            ticks,
        } => {
            json!({ "tick": tick, "kind": "board_started", "seat": seat, "occupant": occupant.0, "ticks": ticks })
        }
        SeatEvent::Boarded { seat, occupant } => {
            json!({ "tick": tick, "kind": "boarded", "seat": seat, "occupant": occupant.0 })
        }
        SeatEvent::LeaveStarted {
            seat,
            occupant,
            ticks,
        } => {
            json!({ "tick": tick, "kind": "leave_started", "seat": seat, "occupant": occupant.0, "ticks": ticks })
        }
        SeatEvent::Left {
            seat,
            occupant,
            position,
            rotation,
            velocity,
            reason,
        } => json!({
            "tick": tick,
            "kind": "left",
            "seat": seat,
            "occupant": occupant.0,
            "position": vec3_json(position),
            "rotation": quat_json(rotation),
            "velocity": vec3_json(velocity),
            "reason": reason.as_str(),
        }),
        SeatEvent::SwitchedSeat {
            occupant,
            from_seat,
            to_seat,
        } => json!({
            "tick": tick,
            "kind": "switched_seat",
            "occupant": occupant.0,
            "from_seat": from_seat,
            "to_seat": to_seat,
        }),
        SeatEvent::Ejected {
            seat,
            occupant,
            position,
            rotation,
            velocity,
            reason,
        } => json!({
            "tick": tick,
            "kind": "ejected",
            "seat": seat,
            "occupant": occupant.0,
            "position": vec3_json(position),
            "rotation": quat_json(rotation),
            "velocity": vec3_json(velocity),
            "reason": reason.as_str(),
        }),
        SeatEvent::Landed {
            carrier_id,
            seat,
            occupant,
            position,
            landing,
        } => json!({
            "tick": tick,
            "kind": "landed",
            "carrier_id": carrier_id.0,
            "seat": seat,
            "occupant": occupant.0,
            "position": vec3_json(position),
            "impact_speed": landing.impact_speed,
            "damage": landing.damage,
            "floor_height": landing.floor_height,
            "airborne_ticks": landing.airborne_ticks,
        }),
        SeatEvent::OccupantKilled {
            seat,
            occupant,
            reason,
        } => json!({
            "tick": tick,
            "kind": "occupant_killed",
            "seat": seat,
            "occupant": occupant.0,
            "reason": reason.as_str(),
        }),
        SeatEvent::CarrierScuttled {
            carrier_id,
            seat,
            occupant,
        } => json!({
            "tick": tick,
            "kind": "carrier_scuttled",
            "carrier_id": carrier_id.0,
            "seat": seat,
            "occupant": occupant.0,
        }),
        SeatEvent::CarrierDestroyed { carrier_id } => {
            json!({ "tick": tick, "kind": "carrier_destroyed", "carrier_id": carrier_id.0 })
        }
        SeatEvent::Refused {
            occupant,
            seat,
            reason,
        } => json!({
            "tick": tick,
            "kind": "refused",
            "occupant": occupant.map(|o| o.0),
            "seat": seat,
            "reason": reason.as_str(),
        }),
    }
}

struct SimArgs<'a> {
    parsed: ParsedConfig,
    carrier_pos: Vec3,
    carrier_rot: Quaternion,
    carrier_vel: Vec3,
    carrier_ang_vel: Vec3,
    carrier_team: u16,
    world: FlatFloorWorld,
    script: &'a [TimedAction],
    dt: f32,
    steps: u64,
    trace: bool,
    mode: Mode,
    provider_name: &'static str,
    mode_name: &'static str,
}

fn run_sim<M: DetMath>(math: &M, args: SimArgs<'_>) -> Result<Value, RpcError> {
    let _fp = args.mode.enter_step();
    let mut carrier =
        SeatCarrier::new(CarrierId(1), args.parsed.carrier).map_err(|e| bad(e.field, e.problem))?;
    carrier.set_team(args.carrier_team);

    let mut hatch = match args.parsed.hatch {
        Some(hp) => {
            let program = Arc::new(
                hatch_mode_def(&hp)
                    .compile()
                    .map_err(|e| bad("config.hatch_mode", e.to_string()))?,
            );
            Some((ModeMachine::new(program), RecordingBody::default()))
        }
        None => None,
    };

    let mut pos = args.carrier_pos;
    let mut rot = args.carrier_rot;
    let mut held_aims: Vec<(u16, Aim)> = Vec::new();
    let mut held_eject_inputs: Vec<(OccupantId, EjectInput)> = Vec::new();
    let mut all_events: Vec<Value> = Vec::new();
    let mut trace_rows: Vec<Value> = if args.trace {
        Vec::with_capacity(args.steps as usize)
    } else {
        Vec::new()
    };
    let mut tick_cmds: Vec<SeatCommand> = Vec::new();
    let mut tick_seat_events: Vec<SeatEvent> = Vec::new();
    let mut tick_mode_events: Vec<ModeEvent> = Vec::new();
    let mut last_report = None;

    for tick in 0..args.steps {
        tick_cmds.clear();
        tick_seat_events.clear();
        tick_mode_events.clear();

        for item in args.script {
            if item.at_tick != tick {
                continue;
            }
            match item.action {
                ScriptAction::Seat(cmd) => tick_cmds.push(cmd),
                ScriptAction::ModeRequest(state_id) => {
                    if let Some((machine, _)) = hatch.as_mut() {
                        machine.request(state_id);
                    }
                }
                ScriptAction::MountAim { seat, aim } => {
                    if let Some(entry) = held_aims.iter_mut().find(|(s, _)| *s == seat) {
                        entry.1 = aim;
                    } else {
                        held_aims.push((seat, aim));
                    }
                }
                ScriptAction::EjectControl { occupant, input } => {
                    if let Some(entry) = held_eject_inputs.iter_mut().find(|(o, _)| *o == occupant) {
                        entry.1 = input;
                    } else {
                        held_eject_inputs.push((occupant, input));
                    }
                }
            }
        }

        let before = Transform::new(pos, rot);
        let next_pos = Vec3::new(
            pos.x + args.carrier_vel.x * args.dt,
            pos.y + args.carrier_vel.y * args.dt,
            pos.z + args.carrier_vel.z * args.dt,
        );
        let next_rot = rot.integrate(args.carrier_ang_vel.scale(args.dt));
        if !next_pos.is_finite() || !next_rot.v.is_finite() || !next_rot.s.is_finite() {
            return Err(bad("carrier", "carrier pose integration overflowed"));
        }
        let after = Transform::new(next_pos, next_rot);
        let pose = CarrierPose {
            before,
            after,
            linear_velocity: args.carrier_vel,
            angular_velocity: args.carrier_ang_vel,
        };
        let input = SeatStepInput {
            pose,
            commands: &tick_cmds,
            seat_aims: &held_aims,
            eject_inputs: &held_eject_inputs,
            mode_report: None,
            mode_events: &[],
            dt: args.dt,
        };

        let report = if let Some((machine, body)) = hatch.as_mut() {
            carrier
                .step_with_mode_machine(
                    &mut ModeDriver {
                        machine,
                        body,
                        hooks: &NoModeHooks,
                        events: &mut tick_mode_events,
                    },
                    math,
                    &args.world,
                    &mut StepHooks {
                        seat: &mut NoSeatHooks,
                        mount: &mut NoMountHooks,
                    },
                    &input,
                    &mut tick_seat_events,
                )
                .map_err(|e| bad(e.field, e.problem))?
        } else {
            carrier
                .step(
                    math,
                    &args.world,
                    &mut NoSeatHooks,
                    &mut NoMountHooks,
                    &input,
                    &mut tick_seat_events,
                )
                .map_err(|e| bad(e.field, e.problem))?
        };

        for ev in &tick_seat_events {
            all_events.push(event_json(tick, ev));
        }

        if args.trace {
            trace_rows.push(json!({
                "tick": tick,
                "occupied": report.occupied_count,
                "free": report.free_count,
                "payload_mass": report.total_payload_mass,
                "airborne_ejectees": report.airborne_ejectees,
                "landed_ejectees": report.landed_ejectees,
                "destroyed": carrier.state().destroyed,
                "mode_state": hatch.as_ref().map(|(m, _)| m.report().state),
            }));
        }

        pos = next_pos;
        rot = next_rot;
        last_report = Some(report);
    }

    let report = last_report.ok_or_else(|| steps_limit("`steps` must be >= 1"))?;
    let mut final_mix = Mix::new(u64::from_le_bytes(*b"RGSEATAG"));
    final_mix.u64(carrier.state_hash());
    if let Some((machine, _)) = &hatch {
        final_mix.u64(machine.report().state_hash);
    }
    let combined_hash = final_mix.finish();

    let seats_json: Vec<Value> = carrier
        .state()
        .seats
        .iter()
        .enumerate()
        .map(|(idx, slot)| {
            let def = &carrier.config().seats[idx];
            let pose = report.seat_poses[idx];
            let (phase_name, ticks_remaining) = match slot.phase {
                SeatPhase::Empty => ("empty", 0u32),
                SeatPhase::Boarding { remaining_ticks } => ("boarding", remaining_ticks),
                SeatPhase::Seated => ("seated", 0),
                SeatPhase::Leaving { remaining_ticks } => ("leaving", remaining_ticks),
            };
            let mount_report = pose.mount_report.map(|mr| {
                json!({
                    "muzzle": transform_json(mr.muzzle),
                    "reaction_torque": vec3_json(mr.reaction_torque),
                    "yaw_accel": mr.yaw_accel,
                    "pitch_accel": mr.pitch_accel,
                    "yaw_at_limit": mr.yaw_at_limit,
                    "pitch_at_limit": mr.pitch_at_limit,
                })
            });
            json!({
                "index": idx,
                "role": role_str(def.role),
                "enabled": slot.enabled,
                "occupant": slot.occupant.map(|o| o.0),
                "team": slot.team,
                "mass": slot.mass,
                "phase": phase_name,
                "ticks_remaining": ticks_remaining,
                "anchor": transform_json(pose.anchor),
                "world": transform_json(pose.world),
                "mount_report": mount_report,
            })
        })
        .collect();

    let ejectees_json: Vec<Value> = carrier
        .state()
        .ejectees
        .iter()
        .map(|ej| {
            let landing = ej.landing().map(|info| {
                json!({
                    "impact_speed": info.impact_speed,
                    "damage": info.damage,
                    "floor_height": info.floor_height,
                    "floor_normal": vec3_json(info.floor_normal),
                    "airborne_ticks": info.airborne_ticks,
                })
            });
            json!({
                "occupant": ej.occupant.0,
                "seat_index": ej.seat_index,
                "phase": if ej.is_landed() { "landed" } else { "airborne" },
                "position": vec3_json(ej.position),
                "velocity": vec3_json(ej.velocity),
                "rotation": quat_json(ej.rotation),
                "airborne_ticks": ej.airborne_ticks,
                "peak_y": ej.peak_y,
                "landing": landing,
            })
        })
        .collect();

    let mode_report_json = hatch.as_ref().map(|(m, _)| {
        let mr = m.report();
        let phase = match mr.phase {
            PhaseReport::Settled { ticks_in_state } => {
                json!({ "kind": "settled", "ticks_in_state": ticks_in_state })
            }
            PhaseReport::Moving {
                transition,
                to,
                elapsed,
                duration,
                ..
            } => json!({
                "kind": "moving",
                "transition": transition,
                "to": to,
                "elapsed": elapsed,
                "duration": duration,
            }),
        };
        json!({
            "tick": mr.tick,
            "state": mr.state,
            "phase": phase,
            "state_hash": format!("0x{:016x}", mr.state_hash),
        })
    });

    let mut out = json!({
        "carrier": {
            "position": vec3_json(pos),
            "rotation": quat_json(rot),
            "forward": vec3_json(rot.rotate(Vec3::new(0.0, 0.0, -1.0))),
            "team": carrier.state().team,
            "destroyed": carrier.state().destroyed,
            "abandoned": carrier.state().abandoned,
            "payload_mass": report.total_payload_mass,
            "mode_report": mode_report_json,
        },
        "capacity": {
            "total": carrier.capacity(),
            "occupied": report.occupied_count,
            "free": report.free_count,
        },
        "seats": seats_json,
        "ejectees": ejectees_json,
        "events": all_events,
        "state_hash": format!("0x{combined_hash:016x}"),
        "steps": args.steps,
        "dt": args.dt,
        "provider": args.provider_name,
        "mode": args.mode_name,
    });
    if args.trace
        && let Some(obj) = out.as_object_mut()
    {
        obj.insert("trace".into(), Value::Array(trace_rows));
    }
    Ok(out)
}

/// `detsim.seats_step`: step one deterministic seat carrier (with optional hatch mode machine and
/// articulated seat mounts) for `steps` fixed ticks under scripted actions.
pub fn seats_step(params: &Value) -> Result<Value, RpcError> {
    let map = if params.is_null() {
        Map::new()
    } else {
        object(params, "")?.clone()
    };
    known(
        &map,
        "",
        &[
            "config", "carrier", "world", "script", "dt", "steps", "provider", "mode", "trace",
        ],
    )?;

    let parsed = parse_config(&map)?;

    let (carrier_pos, carrier_rot, carrier_vel, carrier_ang_vel, carrier_team) =
        if let Some(cv) = map.get("carrier") {
            let cm = object(cv, "carrier")?;
            known(
                cm,
                "carrier",
                &["position", "rotation", "velocity", "angular_velocity", "team"],
            )?;
            (
                vec3_field(cm, "carrier", "position", Vec3::new(0.0, 1.0, 0.0))?,
                quat_field(cm, "carrier", "rotation")?,
                vec3_field(cm, "carrier", "velocity", Vec3::ZERO)?,
                vec3_field(cm, "carrier", "angular_velocity", Vec3::ZERO)?,
                u16_field(cm, "carrier", "team", 0)?,
            )
        } else {
            (
                Vec3::new(0.0, 1.0, 0.0),
                Quaternion::IDENTITY,
                Vec3::ZERO,
                Vec3::ZERO,
                0,
            )
        };

    let world = if let Some(wv) = map.get("world") {
        let wm = object(wv, "world")?;
        known(wm, "world", &["floor_y", "ceiling_y"])?;
        FlatFloorWorld {
            floor_y: num(wm, "world", "floor_y", 0.0)?,
            ceiling_y: opt_num(wm, "world", "ceiling_y", None)?,
            floor_normal: [0.0, 1.0, 0.0],
        }
    } else {
        FlatFloorWorld::at(0.0)
    };

    let script = parse_script(&map)?;

    let dt = num(&map, "", "dt", 1.0 / 60.0)?;
    if !(dt > 0.0 && dt <= 1.0) {
        return Err(bad("dt", "`dt` must be in (0, 1]"));
    }

    let steps = u64_field(&map, "", "steps", 1)?;
    if !(1..=MAX_SEAT_STEPS).contains(&steps) {
        return Err(steps_limit(format!(
            "`steps` must be in 1..={MAX_SEAT_STEPS}, got {steps}"
        )));
    }

    let trace = bool_field(&map, "", "trace", false)?;
    if trace && steps > MAX_SEAT_TRACE {
        return Err(steps_limit(format!(
            "`trace: true` supports at most {MAX_SEAT_TRACE} ticks, got {steps}"
        )));
    }

    let provider_name: &'static str = match map.get("provider") {
        None => "pinned_libm",
        Some(v) => match word(v, "provider", &["pinned_libm", "portable_trig"])? {
            "portable_trig" => "portable_trig",
            _ => "pinned_libm",
        },
    };
    let mode_name: &'static str = match map.get("mode") {
        None => "strict",
        Some(v) => match word(v, "mode", &["strict", "fast"])? {
            "fast" => "fast",
            _ => "strict",
        },
    };
    let mode = if mode_name == "fast" {
        Mode::Fast
    } else {
        Mode::Strict
    };

    let sim_args = SimArgs {
        parsed,
        carrier_pos,
        carrier_rot,
        carrier_vel,
        carrier_ang_vel,
        carrier_team,
        world,
        script: &script,
        dt,
        steps,
        trace,
        mode,
        provider_name,
        mode_name,
    };

    if provider_name == "portable_trig" {
        run_sim(&PortableTrig, sim_args)
    } else {
        run_sim(&PinnedLibm, sim_args)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(err: &RpcError) -> &str {
        err.data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("")
    }

    #[test]
    fn apc_hatch_board_capacity_and_auto_unload() {
        let out = seats_step(&json!({
            "config": {
                "passenger_count": 2,
                "hatch_mode": {
                    "open_ticks": 4,
                    "close_ticks": 3,
                    "start_open": false,
                    "gate_board": true,
                    "gate_leave": true,
                    "auto_unload_passengers": true
                }
            },
            "script": [
                { "at_tick": 0, "action": "board", "occupant": 1 },
                { "at_tick": 1, "action": "mode_request", "state": 1 },
                { "at_tick": 7, "action": "board", "occupant": 1 },
                { "at_tick": 7, "action": "board", "occupant": 2 },
                { "at_tick": 7, "action": "board", "occupant": 3 },
                { "at_tick": 7, "action": "board", "occupant": 4 },
                { "at_tick": 9, "action": "mode_request", "state": 0 },
                { "at_tick": 16, "action": "mode_request", "state": 1 }
            ],
            "steps": 25,
            "trace": true
        }))
        .expect("apc run succeeds");

        assert_eq!(out["capacity"]["total"], 3);
        assert_eq!(out["capacity"]["occupied"], 1);
        assert_eq!(out["seats"][0]["occupant"], 1);
        assert_eq!(out["trace"].as_array().expect("trace").len(), 25);

        let events = out["events"].as_array().expect("events");
        assert!(
            events
                .iter()
                .any(|e| { e["kind"] == "refused" && e["reason"] == "carrier_gate_closed" })
        );
        assert!(
            events
                .iter()
                .any(|e| { e["kind"] == "refused" && e["reason"] == "carrier_full" })
        );
        let auto_left = events
            .iter()
            .filter(|e| e["kind"] == "left" && e["reason"] == "auto_unload")
            .count();
        assert_eq!(auto_left, 2);
    }

    #[test]
    fn pilot_eject_launch_landing_and_destroyed_carrier_determinism() {
        let call = json!({
            "config": {
                "seats": [
                    { "role": "pilot", "local_frame": { "position": [0.0, 1.2, -0.5] } },
                    { "role": "gunner", "local_frame": { "position": [0.0, 1.8, 0.2] }, "mount": { "stabilization": "world" } }
                ],
                "destroyed_policy": { "pilot": "eject", "gunner": "kill" },
                "eject_profile": { "up_speed": 20.0, "inherit_velocity": "carrier_linear" }
            },
            "carrier": {
                "position": [0.0, 2.0, 0.0],
                "velocity": [4.0, 0.0, -6.0],
                "angular_velocity": [0.0, 0.3, 0.0]
            },
            "script": [
                { "at_tick": 0, "action": "board", "occupant": 10, "position": [0.0, 2.0, 0.0] },
                { "at_tick": 0, "action": "board", "occupant": 11, "position": [0.0, 2.0, 0.0] },
                { "at_tick": 1, "action": "mount_aim", "seat": 1, "aim": { "point": [10.0, 4.0, -25.0] } },
                { "at_tick": 20, "action": "destroy_carrier" },
                { "at_tick": 25, "action": "eject_control", "occupant": 10, "wish_forward": 1.0, "wish_right": 0.0 }
            ],
            "steps": 320,
            "provider": "pinned_libm",
            "mode": "strict"
        });
        let strict = seats_step(&call).expect("strict");
        let mut fast_call = call.clone();
        fast_call["mode"] = json!("fast");
        let fast = seats_step(&fast_call).expect("fast");

        assert_eq!(strict["state_hash"], fast["state_hash"]);
        assert_eq!(strict["carrier"]["destroyed"], true);
        assert_eq!(strict["ejectees"].as_array().expect("ejectees").len(), 1);
        assert_eq!(strict["ejectees"][0]["phase"], "landed");
        assert!(
            strict["ejectees"][0]["landing"]["impact_speed"]
                .as_f64()
                .expect("num")
                > 0.0
        );

        let mut portable_call = call;
        portable_call["provider"] = json!("portable_trig");
        let portable = seats_step(&portable_call).expect("portable");
        assert_eq!(portable["ejectees"][0]["phase"], "landed");
    }

    #[test]
    fn refuses_bad_params_and_step_limits() {
        for bad_call in [
            json!({ "unknown_key": 1 }),
            json!({ "dt": 0.0 }),
            json!({ "dt": 2.0 }),
            json!({ "provider": "invalid" }),
            json!({ "mode": "turbo" }),
            json!({ "config": { "seats": [] } }),
            json!({ "config": { "carrier_radius": -1.0 } }),
            json!({ "carrier": { "rotation": [0.0, 0.0, 0.0, 0.0] } }),
            json!({ "script": [{ "at_tick": 0, "action": "bogus" }] }),
        ] {
            let err = seats_step(&bad_call).expect_err("must fail");
            assert_eq!(code(&err), "seats_bad_params", "for {bad_call}");
        }

        let err = seats_step(&json!({ "steps": 0 })).expect_err("zero steps");
        assert_eq!(code(&err), "seats_steps_limit");
        let err = seats_step(&json!({ "steps": 5000, "trace": true })).expect_err("trace limit");
        assert_eq!(code(&err), "seats_steps_limit");
    }
}
