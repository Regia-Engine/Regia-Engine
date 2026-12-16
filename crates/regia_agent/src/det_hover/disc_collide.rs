// SPDX-License-Identifier: MPL-2.0
//! `detsim.hover_fleet_disc_collide`: step a [`HoverFleet`] of up to [`MAX_FLEET_HULLS`] hulls
//! with the ground-plane disc-parity contact pass ([`HoverFleet::resolve_disc_contacts_with`],
//! ADR-15576), stateless.
//!
//! Errors: `hover_bad_params` (`data.field`, `data.reason`), `hover_bad_input` and
//! `hover_steps_limit` (`steps` outside 1 to [`MAX_FLEET_STEPS`]).

use regia_detsim::hover::host::{
    ContactRecord, DiscActor, DiscBody, DiscFloorRule, DiscPassOrder, DiscPushParams, DiscRam, DiscRole,
    EntityId, FlatFloor, FleetHull, FleetInput, HoverBody, HoverDiscOutput, HoverDiscScratch, HoverDiscSetup,
    HoverFleet, HullDiscCollider, HullDiscState, LibmBare, PinnedLibm, RamDamageParams, RamMassRule,
    ResponseRule,
};
use regia_detsim::hover::{ClimbTuning, HoverLimits, HoverParams, WorldPhysics};
use regia_detsim::tick::tick_dt;
use serde_json::{Map, Value, json};

use super::fleet_collide::{MAX_FLEET_HULLS, MAX_FLEET_STEPS};
use super::{bad_input, bad_params, f32_of, object, overlay};
use crate::protocol::{INVALID_PARAMS, RpcError};

const GUIDE_PAGE: &str = "book/agents/det-hover-disc-parity.md";
const MAX_HULL_TYPES: usize = 8;
const MAX_ACTORS: usize = 64;
const MAX_LISTED_RECORDS: usize = 256;

fn steps_limit(v: &Value) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "hover_steps_limit",
        format!("[hover_steps_limit] `steps` = {v} is not a whole number from 1 to {MAX_FLEET_STEPS}"),
        format!("split a longer run into calls; see {GUIDE_PAGE}"),
    )
}

fn array<'a>(params: &'a Value, key: &str, max: usize) -> Result<&'a [Value], RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(&[]),
        Some(Value::Array(items)) if items.len() <= max => Ok(items),
        Some(Value::Array(_)) => Err(bad_params(
            key,
            "too_many",
            format!("`{key}` holds more than {max} entries"),
        )),
        Some(_) => Err(bad_params(key, "wrong_type", format!("`{key}` must be an array"))),
    }
}

fn opt_f32(map: &Map<String, Value>, key: &str, what: &str, default: f32) -> Result<f32, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => f32_of(v, what),
    }
}

fn opt_bool(map: &Map<String, Value>, key: &str, what: &str, default: bool) -> Result<bool, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(bad_params(
            what,
            "wrong_type",
            format!("`{what}` must be a boolean"),
        )),
    }
}

fn opt_bool_some(map: &Map<String, Value>, key: &str, what: &str) -> Result<Option<bool>, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(bad_params(
            what,
            "wrong_type",
            format!("`{what}` must be a boolean"),
        )),
    }
}

fn opt_u32(map: &Map<String, Value>, key: &str, what: &str) -> Result<Option<u32>, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| {
                bad_params(
                    what,
                    "wrong_type",
                    format!("`{what}` must be an unsigned 32-bit integer"),
                )
            }),
    }
}

fn floats<const N: usize>(value: Option<&Value>, what: &str) -> Result<Option<[f32; N]>, RpcError> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let items = value
        .as_array()
        .filter(|a| a.len() == N)
        .ok_or_else(|| bad_input(format!("`{what}` must be an array of {N} numbers")))?;
    let mut out = [0.0_f32; N];
    for (slot, item) in out.iter_mut().zip(items) {
        *slot = f32_of(item, what)?;
    }
    Ok(Some(out))
}

fn parse_role(value: Option<&Value>, what: &str) -> Result<Option<DiscRole>, RpcError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => match s.as_str() {
            "hull" => Ok(Some(DiscRole::Hull)),
            "foot" => Ok(Some(DiscRole::Foot)),
            "building" => Ok(Some(DiscRole::Building)),
            "wreck" => Ok(Some(DiscRole::Wreck)),
            _ => Err(bad_params(
                what,
                "bad_role",
                format!("`{what}` must be \"hull\", \"foot\", \"building\" or \"wreck\""),
            )),
        },
        Some(_) => Err(bad_params(
            what,
            "wrong_type",
            format!("`{what}` must be a string"),
        )),
    }
}

fn role_name(role: DiscRole) -> &'static str {
    match role {
        DiscRole::Hull => "hull",
        DiscRole::Foot => "foot",
        DiscRole::Building => "building",
        DiscRole::Wreck => "wreck",
    }
}

fn parse_mass_rule(value: Option<&Value>, default: RamMassRule) -> Result<RamMassRule, RpcError> {
    match value {
        None | Some(Value::Null) => Ok(default),
        Some(Value::String(s)) => match s.as_str() {
            "striker_or_self_on_static" => Ok(RamMassRule::StrikerOrSelfOnStatic),
            "self_mass" => Ok(RamMassRule::SelfMass),
            "combined_mass" => Ok(RamMassRule::CombinedMass),
            "min_positive_mass" => Ok(RamMassRule::MinPositiveMass),
            "reduced_mass" => Ok(RamMassRule::ReducedMass),
            _ => Err(bad_params(
                "ram.mass_rule",
                "bad_mass_rule",
                "`ram.mass_rule` must be striker_or_self_on_static, self_mass, combined_mass, min_positive_mass or reduced_mass",
            )),
        },
        Some(_) => Err(bad_params(
            "ram.mass_rule",
            "wrong_type",
            "`ram.mass_rule` must be a string",
        )),
    }
}

fn parse_floor_rule(value: Option<&Value>, default: DiscFloorRule) -> Result<DiscFloorRule, RpcError> {
    match value {
        None | Some(Value::Null) => Ok(default),
        Some(Value::String(s)) => match s.as_str() {
            "flat" => Ok(DiscFloorRule::Flat),
            "same_layer" => Ok(DiscFloorRule::SameLayer),
            _ => Err(bad_params(
                "disc.floor",
                "bad_floor_rule",
                "`disc.floor` must be \"flat\", \"same_layer\" or { below_m, above_m, tall_above_m }",
            )),
        },
        Some(Value::Object(map)) => {
            let (db, da, dt) = match default {
                DiscFloorRule::Bands {
                    below_m,
                    above_m,
                    tall_above_m,
                } => (below_m, above_m, tall_above_m),
                _ => (4.0, 6.0, 40.0),
            };
            Ok(DiscFloorRule::Bands {
                below_m: opt_f32(map, "below_m", "disc.floor.below_m", db)?,
                above_m: opt_f32(map, "above_m", "disc.floor.above_m", da)?,
                tall_above_m: opt_f32(map, "tall_above_m", "disc.floor.tall_above_m", dt)?,
            })
        }
        Some(_) => Err(bad_params(
            "disc.floor",
            "wrong_type",
            "`disc.floor` must be a string or an object",
        )),
    }
}

fn parse_disc_params(params: &Value, base: DiscPushParams) -> Result<DiscPushParams, RpcError> {
    let Some(map) = object(params, "disc")? else {
        return Ok(base);
    };
    let rule = match map.get("rule") {
        None | Some(Value::Null) => base.rule,
        Some(Value::String(s)) => match s.as_str() {
            "legacy" => ResponseRule::Legacy,
            "energy_safe" => ResponseRule::EnergySafe,
            _ => {
                return Err(bad_params(
                    "disc.rule",
                    "bad_rule",
                    "`disc.rule` must be \"legacy\" or \"energy_safe\"",
                ));
            }
        },
        Some(_) => {
            return Err(bad_params(
                "disc.rule",
                "wrong_type",
                "`disc.rule` must be a string",
            ));
        }
    };
    Ok(DiscPushParams {
        push_share: opt_f32(map, "push_share", "disc.push_share", base.push_share)?,
        degenerate_dist_m: opt_f32(
            map,
            "degenerate_dist_m",
            "disc.degenerate_dist_m",
            base.degenerate_dist_m,
        )?,
        exchange_restitution: opt_f32(
            map,
            "exchange_restitution",
            "disc.exchange_restitution",
            base.exchange_restitution,
        )?,
        slide_keep: opt_f32(map, "slide_keep", "disc.slide_keep", base.slide_keep)?,
        slide_sign_min_m_s: opt_f32(
            map,
            "slide_sign_min_m_s",
            "disc.slide_sign_min_m_s",
            base.slide_sign_min_m_s,
        )?,
        static_restitution: opt_f32(
            map,
            "static_restitution",
            "disc.static_restitution",
            base.static_restitution,
        )?,
        bounce_min_m_s: opt_f32(map, "bounce_min_m_s", "disc.bounce_min_m_s", base.bounce_min_m_s)?,
        pair_speed_ceiling_m_s: opt_f32(
            map,
            "pair_speed_ceiling_m_s",
            "disc.pair_speed_ceiling_m_s",
            base.pair_speed_ceiling_m_s,
        )?,
        airborne_clear_mover_m: opt_f32(
            map,
            "airborne_clear_mover_m",
            "disc.airborne_clear_mover_m",
            base.airborne_clear_mover_m,
        )?,
        airborne_clear_fixed_m: opt_f32(
            map,
            "airborne_clear_fixed_m",
            "disc.airborne_clear_fixed_m",
            base.airborne_clear_fixed_m,
        )?,
        floor: parse_floor_rule(map.get("floor"), base.floor)?,
        crush_speed_m_s: opt_f32(
            map,
            "crush_speed_m_s",
            "disc.crush_speed_m_s",
            base.crush_speed_m_s,
        )?,
        crush_layer_gap_m: opt_f32(
            map,
            "crush_layer_gap_m",
            "disc.crush_layer_gap_m",
            base.crush_layer_gap_m,
        )?,
        crush_foot_reach_m: opt_f32(
            map,
            "crush_foot_reach_m",
            "disc.crush_foot_reach_m",
            base.crush_foot_reach_m,
        )?,
        rule,
        filter: base.filter,
    })
}

fn parse_ram_params(params: &Value, base: RamDamageParams) -> Result<Option<RamDamageParams>, RpcError> {
    match params.get("ram") {
        None | Some(Value::Null) | Some(Value::Bool(true)) => Ok(Some(base)),
        Some(Value::Bool(false)) => Ok(None),
        Some(Value::Object(map)) => Ok(Some(RamDamageParams {
            dynamic_k: opt_f32(map, "dynamic_k", "ram.dynamic_k", base.dynamic_k)?,
            static_k: opt_f32(map, "static_k", "ram.static_k", base.static_k)?,
            divisor: opt_f32(map, "divisor", "ram.divisor", base.divisor)?,
            min_closing_m_s: opt_f32(
                map,
                "min_closing_m_s",
                "ram.min_closing_m_s",
                base.min_closing_m_s,
            )?,
            max_damage: opt_u32(map, "max_damage", "ram.max_damage")?.unwrap_or(base.max_damage),
            mass_rule: parse_mass_rule(map.get("mass_rule"), base.mass_rule)?,
            include_foot: opt_bool(map, "include_foot", "ram.include_foot", base.include_foot)?,
        })),
        Some(_) => Err(bad_params(
            "ram",
            "wrong_type",
            "`ram` must be an object, true or false",
        )),
    }
}

fn parse_hull_types(params: &Value) -> Result<(Vec<FleetHull>, Vec<HullDiscCollider>), RpcError> {
    let entries = array(params, "hull_types", MAX_HULL_TYPES)?;
    let mut hulls = Vec::new();
    let mut colliders = Vec::new();
    for entry in entries {
        let map = entry
            .as_object()
            .ok_or_else(|| bad_params("hull_types", "wrong_type", "a hull type is an object"))?;
        let hp: HoverParams = overlay(
            &HoverParams::DEFAULT_HULL,
            object(entry, "params")?,
            "hull_types.params",
            true,
        )?;
        hp.validate().map_err(|e| {
            bad_params(
                &format!("hull_types.params.{}", e.field),
                e.kind.code(),
                e.to_string(),
            )
        })?;
        let half_length = opt_f32(map, "half_length", "hull_types.half_length", 2.0)?;
        let half_width = opt_f32(map, "half_width", "hull_types.half_width", 1.0)?;
        for (field, v) in [("half_length", half_length), ("half_width", half_width)] {
            if !(v > 0.0 && v <= 1.0e4) {
                return Err(bad_params(
                    &format!("hull_types.{field}"),
                    "out_of_range",
                    format!("`{field}` = {v} must be above 0 and at most 10000"),
                ));
            }
        }
        hulls.push(FleetHull::new(hp, half_length, half_width));
        colliders.push(HullDiscCollider {
            radius_m: opt_f32(
                map,
                "radius_m",
                "hull_types.radius_m",
                HullDiscCollider::DEFAULT.radius_m,
            )?,
            mass_kg: opt_f32(
                map,
                "mass_kg",
                "hull_types.mass_kg",
                HullDiscCollider::DEFAULT.mass_kg,
            )?,
            role: parse_role(map.get("role"), "hull_types.role")?.unwrap_or(DiscRole::Hull),
            anchor: opt_bool(map, "anchor", "hull_types.anchor", false)?,
        });
    }
    if hulls.is_empty() {
        hulls.push(FleetHull::new(HoverParams::DEFAULT_HULL, 2.0, 1.0));
        colliders.push(HullDiscCollider::DEFAULT);
    }
    Ok((hulls, colliders))
}

fn parse_actors(params: &Value, next_default_id: u32) -> Result<Vec<DiscActor>, RpcError> {
    let entries = array(params, "actors", MAX_ACTORS)?;
    let mut actors = Vec::with_capacity(entries.len());
    for (idx, entry) in entries.iter().enumerate() {
        let map = entry
            .as_object()
            .ok_or_else(|| bad_params("actors", "wrong_type", "an actor is an object"))?;
        let id =
            opt_u32(map, "id", "actors.id")?.unwrap_or_else(|| next_default_id.saturating_add(idx as u32));
        let pos = floats::<3>(map.get("pos"), "actors.pos")?.unwrap_or([0.0; 3]);
        let vel = floats::<3>(map.get("vel"), "actors.vel")?.unwrap_or([0.0; 3]);
        let role = parse_role(map.get("role"), "actors.role")?.unwrap_or(DiscRole::Building);
        let default_radius = match role {
            DiscRole::Foot => 0.35,
            DiscRole::Building => 5.0,
            DiscRole::Wreck => 2.0,
            DiscRole::Hull => 2.0,
        };
        let radius_m = opt_f32(map, "radius_m", "actors.radius_m", default_radius)?;
        let mass_kg = opt_f32(map, "mass_kg", "actors.mass_kg", 0.0)?;
        let body = DiscBody {
            id: EntityId {
                index: id,
                generation: 0,
            },
            pos,
            vel,
            radius: radius_m,
            role,
            parked: opt_bool(map, "parked", "actors.parked", false)?,
            anchor: opt_bool(map, "anchor", "actors.anchor", false)?,
            airborne: opt_bool(map, "airborne", "actors.airborne", false)?,
            tall: opt_bool(map, "tall", "actors.tall", role == DiscRole::Building)?,
            layer: opt_u32(map, "layer", "actors.layer")?.unwrap_or(0),
            ..DiscBody::new(
                EntityId {
                    index: id,
                    generation: 0,
                },
                pos,
                vel,
                radius_m,
            )
        };
        actors.push(DiscActor::new(body, mass_kg));
    }
    Ok(actors)
}

fn contact_json(c: &ContactRecord, tick: u64) -> Value {
    json!({
        "tick": tick,
        "a": c.a.index,
        "b": c.b.index,
        "normal": [c.normal.x, c.normal.y, c.normal.z],
        "point": [c.point.x, c.point.y, c.point.z],
        "penetration": c.penetration,
        "closing_m_s": c.closing_speed,
    })
}

fn ram_json(r: &DiscRam, tick: u64) -> Value {
    json!({
        "tick": tick,
        "a": r.a.index,
        "b": r.b.index,
        "is_static": r.is_static,
        "closing_m_s": r.closing_m_s,
        "mass_for_a_kg": r.mass_for_a_kg,
        "mass_for_b_kg": r.mass_for_b_kg,
        "damage_a": r.damage_a,
        "damage_b": r.damage_b,
        "point": r.point,
        "normal": r.normal,
    })
}

fn disc_digest(fleet: &HoverFleet, actors: &[DiscActor], total_damage: u64) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    for body in fleet.bodies() {
        let s = &body.state;
        for w in body.pos.into_iter().chain(s.velocity).chain([s.yaw, s.altitude]) {
            feed(&w.to_bits().to_le_bytes());
        }
    }
    for actor in actors {
        for w in actor.body.pos.into_iter().chain(actor.body.vel) {
            feed(&w.to_bits().to_le_bytes());
        }
    }
    feed(&total_damage.to_le_bytes());
    format!("{h:016x}")
}

/// `detsim.hover_fleet_disc_collide`: step a fleet of lockstep hover hulls with the ground-plane
/// disc-parity contact pass (roles, parked/mobile anchors, tunnel floors, airborne clearance, ram
/// and smash damage formula, and foot crush detection).
pub(crate) fn hover_fleet_disc_collide(params: &Value) -> Result<Value, RpcError> {
    hover_fleet_disc_collide_inner(params).map_err(|mut error| {
        if let Some(Value::String(hint)) = error.data.as_mut().and_then(|data| data.get_mut("hint")) {
            *hint = hint.replace("book/agents/det-hover.md", GUIDE_PAGE);
        }
        error
    })
}

fn hover_fleet_disc_collide_inner(params: &Value) -> Result<Value, RpcError> {
    let steps = match params.get("steps").filter(|v| !v.is_null()) {
        None => 60,
        Some(v) => match v.as_u64() {
            Some(n) if (1..=MAX_FLEET_STEPS).contains(&n) => n,
            _ => return Err(steps_limit(v)),
        },
    };
    let preset_name = match params.get("preset") {
        None | Some(Value::Null) => "default",
        Some(Value::String(s)) if s == "default" || s == "compat" => s.as_str(),
        Some(Value::String(_)) => {
            return Err(bad_params(
                "preset",
                "bad_preset",
                "`preset` must be \"default\" or \"compat\"",
            ));
        }
        Some(_) => {
            return Err(bad_params("preset", "wrong_type", "`preset` must be a string"));
        }
    };
    let compat = preset_name == "compat";
    let base_disc = if compat {
        DiscPushParams::compat_fixture()
    } else {
        DiscPushParams::default()
    };
    let base_ram = if compat {
        RamDamageParams::compat_fixture()
    } else {
        RamDamageParams::default()
    };
    let disc = parse_disc_params(params, base_disc)?;
    let ram = parse_ram_params(params, base_ram)?;
    let check_crush = match params.get("check_crush") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Err(bad_params(
                "check_crush",
                "wrong_type",
                "`check_crush` must be a boolean",
            ));
        }
    };
    let floor_y = match params.get("floor_y") {
        None | Some(Value::Null) => 0.0,
        Some(v) => f32_of(v, "floor_y")?,
    };
    let (hull_types, colliders) = parse_hull_types(params)?;
    let entries = array(params, "hulls", MAX_FLEET_HULLS)?;
    if entries.is_empty() {
        return Err(bad_params(
            "hulls",
            "wrong_type",
            "`hulls` needs at least one hull",
        ));
    }

    let mut fleet = HoverFleet::new(hull_types.clone());
    let mut inputs = Vec::with_capacity(entries.len());
    let mut hull_states = Vec::with_capacity(entries.len());
    let mut hull_floors = Vec::with_capacity(entries.len());
    for (idx, entry) in entries.iter().enumerate() {
        let map = entry
            .as_object()
            .ok_or_else(|| bad_params("hulls", "wrong_type", "a hull is an object"))?;
        let hull_type = match map.get("type") {
            None | Some(Value::Null) => 0,
            Some(v) => v
                .as_u64()
                .filter(|&t| (t as usize) < hull_types.len())
                .ok_or_else(|| bad_params("hulls.type", "out_of_range", "`type` names no hull type"))?
                as u32,
        };
        let (x, y_floor, z) = match map.get("pos").filter(|v| !v.is_null()) {
            None => (0.0, floor_y, 0.0),
            Some(Value::Array(arr)) if arr.len() == 2 => (
                f32_of(&arr[0], "hulls.pos")?,
                floor_y,
                f32_of(&arr[1], "hulls.pos")?,
            ),
            Some(Value::Array(arr)) if arr.len() == 3 => (
                f32_of(&arr[0], "hulls.pos")?,
                f32_of(&arr[1], "hulls.pos")?,
                f32_of(&arr[2], "hulls.pos")?,
            ),
            Some(_) => {
                return Err(bad_input(
                    "`hulls.pos` must be an array of 2 ([x, z]) or 3 ([x, y, z]) numbers",
                ));
            }
        };
        let yaw = opt_f32(map, "yaw", "hulls.yaw", 0.0)?;
        let vel = floats::<3>(map.get("vel"), "hulls.vel")?.unwrap_or([0.0; 3]);
        let axes = floats::<3>(map.get("input"), "hulls.input")?.unwrap_or([0.0; 3]);
        let hp = hull_types[hull_type as usize].params;
        let mut body = HoverBody::at_rest([x, y_floor, z], yaw, &hp);
        body.state.velocity = vel;
        body.state.vertical_vel = vel[1];
        let slot = fleet.push(body, hull_type);
        inputs.push(FleetInput::new(slot, axes));
        hull_floors.push(y_floor);
        let id = opt_u32(map, "id", "hulls.id")?.unwrap_or((idx as u32).saturating_add(1));
        hull_states.push(HullDiscState {
            id: Some(EntityId {
                index: id,
                generation: 0,
            }),
            role: parse_role(map.get("role"), "hulls.role")?,
            parked: opt_bool(map, "parked", "hulls.parked", false)?,
            anchor: opt_bool_some(map, "anchor", "hulls.anchor")?,
            airborne: opt_bool_some(map, "airborne", "hulls.airborne")?,
            tall: opt_bool(map, "tall", "hulls.tall", false)?,
            layer: opt_u32(map, "layer", "hulls.layer")?.unwrap_or(0),
            ..HullDiscState::default()
        });
    }

    let next_actor_id = (entries.len() as u32).saturating_add(100);
    let mut actors = parse_actors(params, next_actor_id)?;

    let setup = HoverDiscSetup {
        colliders: &colliders,
        hull_states: &hull_states,
        disc,
        ram,
        check_crush,
        order: DiscPassOrder::ByEntityId,
    };

    let mut scratch = HoverDiscScratch::with_capacity(entries.len() + actors.len());
    let mut output = HoverDiscOutput::with_capacity(64);
    let mut listed_contacts = Vec::new();
    let mut listed_rams = Vec::new();
    let mut listed_crushes = Vec::new();
    let mut total_contacts = 0_u64;
    let mut total_rams = 0_u64;
    let mut total_damage = 0_u64;
    let mut total_crushes = 0_u64;
    let mut total_overlapping = 0_u64;
    let mut total_pushed = 0_u64;
    let mut total_energy_limited = 0_u64;
    let mut first_tick = Value::Null;
    let floor = FlatFloor(floor_y);

    for tick in 1..=steps {
        fleet.step_all(
            &inputs,
            &floor,
            &WorldPhysics::EARTH,
            &HoverLimits::DEFAULT,
            &ClimbTuning::AIR_TIME,
            tick_dt(),
        );
        // Preserve per-hull floor offset (e.g. tunnel hulls spawned at y = -30).
        for (slot, &hf) in hull_floors.iter().enumerate() {
            if hf.to_bits() != floor_y.to_bits()
                && let Some(b) = fleet.get_mut(slot as u32)
            {
                b.pos[1] = hf + b.state.altitude;
            }
        }
        output.clear();
        let res = if compat {
            fleet.resolve_disc_contacts_with(
                LibmBare,
                &setup,
                &mut actors,
                &mut scratch,
                &mut |_, _| true,
                &mut |_, _| true,
                &mut output,
            )
        } else {
            fleet.resolve_disc_contacts_with(
                PinnedLibm,
                &setup,
                &mut actors,
                &mut scratch,
                &mut |_, _| true,
                &mut |_, _| true,
                &mut output,
            )
        };
        let stats = res.map_err(|e| bad_params(e.field(), e.code(), e.to_string()))?;
        total_overlapping += u64::from(stats.push.overlapping);
        total_pushed += u64::from(stats.push.pushed);
        total_energy_limited += u64::from(stats.push.energy_limited);
        if stats.push.pushed > 0 && first_tick.is_null() {
            first_tick = json!(tick);
        }
        total_contacts += output.contacts.len() as u64;
        total_rams += output.rams.len() as u64;
        total_crushes += output.crushes.len() as u64;
        for c in &output.contacts {
            if listed_contacts.len() < MAX_LISTED_RECORDS {
                listed_contacts.push(contact_json(c, tick));
            }
        }
        for r in &output.rams {
            total_damage += u64::from(r.damage_a) + u64::from(r.damage_b);
            if listed_rams.len() < MAX_LISTED_RECORDS {
                listed_rams.push(ram_json(r, tick));
            }
        }
        for c in &output.crushes {
            if listed_crushes.len() < MAX_LISTED_RECORDS {
                listed_crushes.push(contact_json(c, tick));
            }
        }
    }

    let hulls_json: Vec<Value> = fleet
        .bodies()
        .iter()
        .enumerate()
        .map(|(slot, b)| {
            let id = hull_states[slot].id.map_or(slot as u32 + 1, |e| e.index);
            json!({
                "slot": slot,
                "id": id,
                "pos": b.pos,
                "velocity": b.state.velocity,
                "yaw": b.state.yaw,
                "airborne": hull_states[slot].airborne.unwrap_or(b.state.airborne),
            })
        })
        .collect();
    let actors_json: Vec<Value> = actors
        .iter()
        .enumerate()
        .map(|(index, a)| {
            json!({
                "index": index,
                "id": a.body.id.index,
                "role": role_name(a.body.role),
                "pos": a.body.pos,
                "velocity": a.body.vel,
            })
        })
        .collect();

    Ok(json!({
        "steps": steps,
        "dt": tick_dt(),
        "preset": preset_name,
        "hulls": hulls_json,
        "actors": actors_json,
        "contacts": { "count": total_contacts, "first_tick": first_tick, "list": listed_contacts },
        "rams": { "count": total_rams, "total_damage": total_damage, "list": listed_rams },
        "crushes": { "count": total_crushes, "list": listed_crushes },
        "stats": {
            "overlapping": total_overlapping,
            "pushed": total_pushed,
            "energy_limited": total_energy_limited,
        },
        "digest": disc_digest(&fleet, &actors, total_damage),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(error: &RpcError) -> Option<&str> {
        error.data.as_ref().and_then(|d| d["code"].as_str())
    }

    #[test]
    fn compat_disc_pass_reports_contacts_ram_damage_and_determinism() {
        let req = json!({
            "preset": "compat",
            "hull_types": [{ "radius_m": 2.5, "mass_kg": 30000.0 }],
            "hulls": [
                { "id": 10, "pos": [-15.0, 0.0], "yaw": core::f32::consts::FRAC_PI_2, "input": [1.0, 0.0, 0.0] },
                { "id": 20, "pos": [0.0, -15.0], "yaw": 0.0, "input": [1.0, 0.0, 0.0] },
                { "id": 25, "pos": [-10.0, 14.0], "yaw": core::f32::consts::FRAC_PI_2, "input": [1.0, 0.0, 0.0] }
            ],
            "actors": [
                { "id": 30, "role": "foot", "pos": [-2.0, 0.0, 15.2], "radius_m": 0.30 }
            ],
            "steps": 300
        });
        let a = hover_fleet_disc_collide(&req).expect("runs");
        let b = hover_fleet_disc_collide(&req).expect("runs");
        assert_eq!(a, b, "same inputs produce bit-identical JSON");
        assert!(a["contacts"]["count"].as_u64().is_some_and(|n| n > 0), "{a}");
        assert!(a["rams"]["total_damage"].as_u64().is_some_and(|n| n > 0), "{a}");
        assert!(a["crushes"]["count"].as_u64().is_some_and(|n| n > 0), "{a}");
    }

    #[test]
    fn tunnel_floor_and_airborne_pilot_rules_apply_over_protocol() {
        let req = json!({
            "preset": "compat",
            "hull_types": [{ "radius_m": 2.5, "mass_kg": 20000.0 }],
            "hulls": [
                { "id": 1, "pos": [0.0, -30.0, 0.0], "vel": [10.0, 0.0, 0.0], "layer": 1 },
                { "id": 2, "pos": [1.0, 0.0, 0.0], "layer": 0 }
            ],
            "actors": [
                { "id": 3, "role": "foot", "pos": [1.0, 6.5, 0.0], "airborne": true, "radius_m": 0.35 }
            ],
            "steps": 1
        });
        let res = hover_fleet_disc_collide(&req).expect("runs");
        assert_eq!(res["contacts"]["count"], 0, "tunnel and airborne pilot clear");
    }

    #[test]
    fn refusals_have_expected_codes_and_guide_hint() {
        let one = json!([{ "pos": [0.0, 0.0] }]);
        for (call, field, reason) in [
            (json!({ "hulls": one, "preset": "bogus" }), "preset", "bad_preset"),
            (
                json!({ "hulls": one, "disc": { "rule": "bogus" } }),
                "disc.rule",
                "bad_rule",
            ),
            (
                json!({ "hulls": one, "ram": { "divisor": 0.0 } }),
                "divisor",
                "bad_ram_params",
            ),
            (
                json!({ "hulls": one, "hull_types": [{ "radius_m": 0.0 }] }),
                "radius_m",
                "bad_disc_collider",
            ),
            (
                json!({ "hulls": [{ "id": 5, "pos": [0.0, 0.0] }], "actors": [{ "id": 5, "pos": [1.0, 0.0, 0.0] }] }),
                "id",
                "duplicate_disc_id",
            ),
        ] {
            let err = hover_fleet_disc_collide(&call).expect_err("refused");
            assert_eq!(code(&err), Some("hover_bad_params"), "{call}");
            let data = err.data.as_ref().expect("data");
            assert_eq!(data["field"].as_str(), Some(field), "{call}");
            assert_eq!(data["reason"].as_str(), Some(reason), "{call}");
            let hint = data["hint"].as_str().unwrap_or("");
            assert!(hint.contains(GUIDE_PAGE), "hint must name {GUIDE_PAGE}: {hint}");
        }
        let err = hover_fleet_disc_collide(&json!({ "hulls": one, "steps": 0 })).expect_err("steps");
        assert_eq!(code(&err), Some("hover_steps_limit"));
        let err = hover_fleet_disc_collide(&json!({ "hulls": [{ "pos": [0.0] }] })).expect_err("pos");
        assert_eq!(code(&err), Some("hover_bad_input"));
    }

    #[test]
    fn schema_registers_ram_union_and_method() {
        let m = crate::schema::method("detsim.hover_fleet_disc_collide").expect("registered");
        let s = m.params_json_schema();
        let ty = &s["properties"]["ram"]["type"];
        let accepts_bool = match ty {
            Value::String(w) => w == "boolean",
            Value::Array(items) => items.iter().any(|i| i.as_str() == Some("boolean")),
            _ => false,
        };
        assert!(accepts_bool, "ram schema must accept boolean (ram: false): {ty}");
    }
}
