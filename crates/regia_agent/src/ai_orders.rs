// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol surface of the wingman plans and the mode-bot orders (ADR-12576,
//! `book/agents/ai-orders.md`).
//!
//! - `ai.wingman_plan` resolves one wingman command for a group of units on a given snapshot and
//!   answers each unit's plan: steer goal, fire gate, callout, the utility option it biases, and the
//!   unit's low-hull report. It runs `regia_detsim::ai::route`, the same function a lockstep game
//!   calls, so slots are taken in sorted-id order whatever order the ids are given in.
//! - `ai.mode_orders` answers every living bot's goal order for one free-for-all, arena, king of the
//!   hill or capture-the-flag snapshot (`regia_detsim::ai::mode_orders`).
//!
//! Both are stateless and read-only: the snapshot is built from the parameters, nothing in the world
//! is read or written, and the same call answers the same numbers on every host. Error codes:
//! `bad_params` (a field is missing, has the wrong shape or is out of range; `data.field` names it)
//! and `unknown_command` (`command.kind` is not a wingman command; `data.known` lists them).

use regia_detsim::ai::{
    AiLevel, AiUnitView, AiWorld, BotBody, CalloutId, CtfRole, EnemySight, FireGate, FlagView, HillView,
    KothIntent, ModeKind, Objectives, OptionId, Pickup, ReupRole, Stance, WingmanCommand, WingmanFormation,
    mode_orders as detsim_mode_orders, report, route,
};
use serde_json::{Map, Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

/// Most units in one `ai.wingman_plan` snapshot, and most ids one command is routed to.
pub const MAX_UNITS: usize = 256;
/// Most bots, contacts, flags or pickups in one `ai.mode_orders` call.
pub const MAX_BOTS: usize = 256;

/// Every `command.kind` `ai.wingman_plan` accepts, in the order the book lists them.
pub const COMMAND_KINDS: [&str; 18] = [
    "follow",
    "advance",
    "flank",
    "attack_target",
    "attack_at_will",
    "escort",
    "escort_commander",
    "hold",
    "defend_point",
    "defend_entity",
    "patrol",
    "collect_scrap",
    "regroup",
    "retreat",
    "pickup_pilot",
    "cease_fire",
    "weapons_free",
    "stance",
];

const HINT: &str = "see book/agents/ai-orders.md for the fields and their valid ranges";

fn bad(field: &str, message: impl Into<String>) -> RpcError {
    let mut error = RpcError::new(INVALID_PARAMS, "bad_params", message, HINT);
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("field".into(), Value::String(field.into()));
    }
    error
}

fn unknown_command(kind: &str) -> RpcError {
    let mut error = RpcError::new(
        INVALID_PARAMS,
        "unknown_command",
        format!("`command.kind` `{kind}` is not a wingman command"),
        "use one of `data.known`; see book/agents/ai-orders.md",
    );
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("known".into(), json!(COMMAND_KINDS));
    }
    error
}

fn finite(value: &Value, field: &str) -> Result<f32, RpcError> {
    value
        .as_f64()
        .map(|n| n as f32)
        .filter(|n| n.is_finite())
        .ok_or_else(|| bad(field, format!("`{field}` must be a finite number")))
}

fn opt_number(map: &Map<String, Value>, key: &str, field: &str, default: f32) -> Result<f32, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => finite(value, field),
    }
}

fn opt_bool(map: &Map<String, Value>, key: &str, field: &str, default: bool) -> Result<bool, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value
            .as_bool()
            .ok_or_else(|| bad(field, format!("`{field}` must be true or false"))),
    }
}

fn vec3(value: &Value, field: &str) -> Result<[f32; 3], RpcError> {
    let items = value
        .as_array()
        .filter(|a| a.len() == 3)
        .ok_or_else(|| bad(field, format!("`{field}` must be [x, y, z]")))?;
    let mut out = [0.0_f32; 3];
    for (slot, item) in out.iter_mut().zip(items) {
        *slot = finite(item, field)?;
    }
    Ok(out)
}

fn req_vec3(map: &Map<String, Value>, key: &str, field: &str) -> Result<[f32; 3], RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Err(bad(field, format!("`{field}` is required"))),
        Some(value) => vec3(value, field),
    }
}

fn opt_vec3(
    map: &Map<String, Value>,
    key: &str,
    field: &str,
    default: [f32; 3],
) -> Result<[f32; 3], RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => vec3(value, field),
    }
}

fn id_value(value: &Value, field: &str) -> Result<u32, RpcError> {
    value
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| bad(field, format!("`{field}` must be an entity id 0..=4294967295")))
}

fn req_id(map: &Map<String, Value>, key: &str, field: &str) -> Result<u32, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Err(bad(field, format!("`{field}` is required"))),
        Some(value) => id_value(value, field),
    }
}

fn req_team(map: &Map<String, Value>, field: &str) -> Result<u8, RpcError> {
    // A wrong type answers the same `bad_params` error as a missing team, naming the full field path.
    let required = || bad(field, format!("`{field}` is required: an integer 0..=255"));
    let team = crate::params::opt_u64(map, "team")
        .map_err(|_| required())?
        .ok_or_else(required)?;
    u8::try_from(team).map_err(|_| required())
}

fn opt_u64(params: &Value, key: &str) -> Result<u64, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(0),
        Some(value) => value
            .as_u64()
            .ok_or_else(|| bad(key, format!("`{key}` must be a non-negative integer"))),
    }
}

fn list<'a>(params: &'a Value, key: &str, required: bool, max: usize) -> Result<&'a [Value], RpcError> {
    match params.get(key) {
        None | Some(Value::Null) if required => Err(bad(key, format!("`{key}` is required"))),
        None | Some(Value::Null) => Ok(&[]),
        Some(Value::Array(items)) if items.len() <= max => Ok(items),
        Some(Value::Array(_)) => Err(bad(key, format!("`{key}` holds more than {max} entries"))),
        Some(_) => Err(bad(key, format!("`{key}` must be an array"))),
    }
}

fn entry<'a>(value: &'a Value, field: &str) -> Result<&'a Map<String, Value>, RpcError> {
    value
        .as_object()
        .ok_or_else(|| bad(field, format!("`{field}` must be an object")))
}

fn stance_name(stance: Stance) -> &'static str {
    match stance {
        Stance::Aggressive => "aggressive",
        Stance::Defensive => "defensive",
        Stance::HoldFire => "hold_fire",
    }
}

fn parse_stance(value: Option<&Value>, field: &str) -> Result<Stance, RpcError> {
    match value.and_then(Value::as_str) {
        Some("aggressive") => Ok(Stance::Aggressive),
        Some("defensive") => Ok(Stance::Defensive),
        Some("hold_fire") => Ok(Stance::HoldFire),
        _ => Err(bad(
            field,
            format!("`{field}` must be \"aggressive\", \"defensive\" or \"hold_fire\""),
        )),
    }
}

fn option_name(option: OptionId) -> &'static str {
    match option {
        OptionId::Push => "push",
        OptionId::Hold => "hold",
        OptionId::Strafe => "strafe",
        OptionId::Dogfight => "dogfight",
        OptionId::Kite => "kite",
        OptionId::Retreat => "retreat",
        OptionId::Regroup => "regroup",
        OptionId::Defend => "defend",
        OptionId::CollectScrap => "collect_scrap",
        OptionId::Escort => "escort",
        OptionId::Flank => "flank",
        OptionId::FocusFire => "focus_fire",
    }
}

/// One snapshot unit: `AiUnitView::new` (a full-hull, weapons-free, aggressive Medium unit at rest
/// with the default tables) with the fields a wingman plan reads overridden from the entry.
fn unit_view(value: &Value, index: usize) -> Result<AiUnitView, RpcError> {
    let field = |key: &str| format!("world.units[{index}].{key}");
    let map = entry(value, &format!("world.units[{index}]"))?;
    let id = req_id(map, "id", &field("id"))?;
    let team = req_team(map, &field("team"))?;
    let pos = req_vec3(map, "pos", &field("pos"))?;
    let mut unit = AiUnitView::new(id, team, pos);
    unit.yaw = opt_number(map, "yaw", &field("yaw"), unit.yaw)?;
    unit.vel = opt_vec3(map, "vel", &field("vel"), unit.vel)?;
    let hull = opt_number(map, "hull_pct", &field("hull_pct"), unit.hull_pct)?;
    if !(0.0..=1.0).contains(&hull) {
        return Err(bad(&field("hull_pct"), "`hull_pct` must be in 0..=1"));
    }
    unit.hull_pct = hull;
    let radius = opt_number(map, "radius", &field("radius"), unit.radius)?;
    if radius <= 0.0 {
        return Err(bad(&field("radius"), "`radius` must be above 0"));
    }
    unit.radius = radius;
    unit.is_unit = opt_bool(map, "is_unit", &field("is_unit"), unit.is_unit)?;
    unit.on_foot = opt_bool(map, "on_foot", &field("on_foot"), unit.on_foot)?;
    unit.is_commander = opt_bool(map, "is_commander", &field("is_commander"), unit.is_commander)?;
    unit.weapons_free = opt_bool(map, "weapons_free", &field("weapons_free"), unit.weapons_free)?;
    if let Some(value) = map.get("stance").filter(|v| !v.is_null()) {
        unit.stance = parse_stance(Some(value), &field("stance"))?;
    }
    unit.reup = match map.get("reup").filter(|v| !v.is_null()).map(Value::as_str) {
        None => ReupRole::None,
        Some(Some("none")) => ReupRole::None,
        Some(Some("repair")) => ReupRole::Repair,
        Some(Some("supply")) => ReupRole::Supply,
        Some(_) => {
            return Err(bad(
                &field("reup"),
                "`reup` must be \"none\", \"repair\" or \"supply\"",
            ));
        }
    };
    Ok(unit)
}

fn world(params: &Value) -> Result<AiWorld, RpcError> {
    let map = match params.get("world") {
        Some(Value::Object(map)) => map,
        None | Some(Value::Null) => return Err(bad("world", "`world` is required")),
        Some(_) => return Err(bad("world", "`world` must be an object")),
    };
    let units = match map.get("units") {
        Some(Value::Array(items)) if items.len() <= MAX_UNITS => items,
        Some(Value::Array(_)) => {
            return Err(bad(
                "world.units",
                format!("`world.units` holds more than {MAX_UNITS} units"),
            ));
        }
        None | Some(Value::Null) => return Err(bad("world.units", "`world.units` is required")),
        Some(_) => return Err(bad("world.units", "`world.units` must be an array")),
    };
    let mut views = units
        .iter()
        .enumerate()
        .map(|(index, value)| unit_view(value, index))
        .collect::<Result<Vec<_>, _>>()?;
    // The snapshot is documented in entity-id order; a repeated id would make `route` pick one at random.
    views.sort_by_key(|u| u.id);
    if let Some(pair) = views.windows(2).find(|pair| pair[0].id == pair[1].id) {
        return Err(bad(
            "world.units",
            format!("entity id {} appears twice in `world.units`", pair[0].id),
        ));
    }
    let tick = match map.get("tick") {
        None | Some(Value::Null) => 0,
        Some(value) => value
            .as_u64()
            .ok_or_else(|| bad("world.tick", "`world.tick` must be a non-negative integer"))?,
    };
    let world_seed = match map.get("world_seed") {
        None | Some(Value::Null) => 0,
        Some(value) => value.as_u64().ok_or_else(|| {
            bad(
                "world.world_seed",
                "`world.world_seed` must be a non-negative integer",
            )
        })?,
    };
    Ok(AiWorld {
        tick,
        world_seed,
        units: views,
    })
}

/// The `command` object as a [`WingmanCommand`].
fn command(params: &Value) -> Result<WingmanCommand, RpcError> {
    let map = match params.get("command") {
        Some(Value::Object(map)) => map,
        None | Some(Value::Null) => return Err(bad("command", "`command` is required")),
        Some(_) => return Err(bad("command", "`command` must be an object")),
    };
    let kind = map
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| bad("command.kind", "`command.kind` is required: a string"))?;
    let leader = || req_id(map, "leader", "command.leader");
    let point = || req_vec3(map, "point", "command.point");
    Ok(match kind {
        "follow" => {
            let formation = match map.get("formation").filter(|v| !v.is_null()) {
                None => WingmanFormation::Wedge,
                Some(value) => value.as_str().and_then(WingmanFormation::parse).ok_or_else(|| {
                    bad(
                        "command.formation",
                        "`command.formation` must be \"line\", \"wedge\", \"column\" or \"loose\"",
                    )
                })?,
            };
            WingmanCommand::Follow {
                leader: leader()?,
                formation,
                close: opt_bool(map, "close", "command.close", false)?,
            }
        }
        "advance" => WingmanCommand::Advance { leader: leader()? },
        "flank" => WingmanCommand::Flank { leader: leader()? },
        "attack_target" => WingmanCommand::AttackTarget {
            target: req_id(map, "target", "command.target")?,
        },
        "attack_at_will" => WingmanCommand::AttackAtWill,
        "escort" => WingmanCommand::Escort { leader: leader()? },
        "escort_commander" => WingmanCommand::EscortCommander,
        "hold" => WingmanCommand::Hold {
            point: opt_vec3(map, "point", "command.point", [0.0; 3])?,
        },
        "defend_point" => WingmanCommand::DefendPoint { point: point()? },
        "defend_entity" => WingmanCommand::DefendEntity {
            entity: req_id(map, "entity", "command.entity")?,
        },
        "patrol" => WingmanCommand::Patrol {
            a: req_vec3(map, "a", "command.a")?,
            b: req_vec3(map, "b", "command.b")?,
            toward_b: opt_bool(map, "toward_b", "command.toward_b", true)?,
        },
        "collect_scrap" => WingmanCommand::CollectScrap,
        "regroup" => WingmanCommand::Regroup { leader: leader()? },
        "retreat" => WingmanCommand::Retreat,
        "pickup_pilot" => WingmanCommand::PickupPilot {
            pilot: req_id(map, "pilot", "command.pilot")?,
        },
        "cease_fire" => WingmanCommand::CeaseFire,
        "weapons_free" => WingmanCommand::WeaponsFree,
        "stance" => WingmanCommand::Stance(parse_stance(map.get("stance"), "command.stance")?),
        other => return Err(unknown_command(other)),
    })
}

fn fire_json(fire: FireGate) -> (&'static str, Value) {
    match fire {
        FireGate::WeaponsFree => ("weapons_free", Value::Null),
        FireGate::CeaseFire => ("cease_fire", Value::Null),
        FireGate::TargetOnly(target) => ("target_only", json!(target)),
    }
}

/// `ai.wingman_plan`: one command routed to `units` on the `world` snapshot (ADR-12576 (1)).
pub fn wingman_plan(params: &Value) -> Result<Value, RpcError> {
    let world = world(params)?;
    let command = command(params)?;
    let ids = list(params, "units", true, MAX_UNITS)?
        .iter()
        .enumerate()
        .map(|(index, value)| id_value(value, &format!("units[{index}]")))
        .collect::<Result<Vec<u32>, _>>()?;
    let mut sorted = ids.clone();
    sorted.sort_unstable();
    sorted.dedup();
    let missing: Vec<u32> = sorted
        .iter()
        .copied()
        .filter(|id| !world.units.iter().any(|u| u.id == *id))
        .collect();
    let plans = route(&command, &sorted, &world);
    // `route` slots members by their rank among the sorted ids it was given, missing ones included.
    let plans: Vec<Value> = plans
        .iter()
        .map(|(id, plan)| {
            let slot = sorted.iter().position(|other| other == id).unwrap_or(0);
            let unit_report = world.units.iter().find(|u| u.id == *id).and_then(report);
            let (fire, fire_target) = fire_json(plan.fire);
            json!({
                "id": id,
                "slot": slot,
                "steer": plan.steer.map(|goal| json!({
                    "point": goal.point,
                    "arrive_m": goal.arrive_m,
                    "anchor_vel": goal.anchor_vel,
                })),
                "fire": fire,
                "fire_target": fire_target,
                "callout": plan.callout.map(CalloutId::name),
                "option_bias": plan.option_bias.map(option_name),
                "report": unit_report.map(CalloutId::name),
            })
        })
        .collect();
    let stance = match command {
        WingmanCommand::Stance(stance) => Value::String(stance_name(stance).into()),
        _ => Value::Null,
    };
    Ok(json!({
        "command": params.get("command").and_then(|c| c.get("kind")).cloned().unwrap_or(Value::Null),
        "stance": stance,
        "plans": plans,
        "missing": missing,
    }))
}

fn mode(params: &Value) -> Result<ModeKind, RpcError> {
    let required = || {
        bad(
            "mode",
            "`mode` is required: \"ffa\", \"arena\", \"koth\" or \"ctf\"",
        )
    };
    match crate::params::opt_str(params, "mode").map_err(|_| required())? {
        Some("ffa") => Ok(ModeKind::Ffa),
        Some("arena") => Ok(ModeKind::Arena),
        Some("koth") => Ok(ModeKind::Koth),
        Some("ctf") => Ok(ModeKind::Ctf),
        _ => Err(required()),
    }
}

fn bot(value: &Value, index: usize) -> Result<BotBody, RpcError> {
    let field = |key: &str| format!("bots[{index}].{key}");
    let map = entry(value, &format!("bots[{index}]"))?;
    let hull_pct = opt_number(map, "hull_pct", &field("hull_pct"), 1.0)?;
    if !(0.0..=1.0).contains(&hull_pct) {
        return Err(bad(&field("hull_pct"), "`hull_pct` must be in 0..=1"));
    }
    let level = match map.get("level").filter(|v| !v.is_null()) {
        None => AiLevel::Medium,
        Some(value) => value.as_str().and_then(AiLevel::parse).ok_or_else(|| {
            bad(
                &field("level"),
                "`level` must be \"easy\", \"medium\" or \"hard\"",
            )
        })?,
    };
    Ok(BotBody {
        id: req_id(map, "id", &field("id"))?,
        team: req_team(map, &field("team"))?,
        pos: req_vec3(map, "pos", &field("pos"))?,
        hull_pct,
        level,
        carrying_flag: opt_bool(map, "carrying_flag", &field("carrying_flag"), false)?,
    })
}

fn contact(value: &Value, index: usize) -> Result<EnemySight, RpcError> {
    let field = |key: &str| format!("contacts[{index}].{key}");
    let map = entry(value, &format!("contacts[{index}]"))?;
    Ok(EnemySight {
        id: req_id(map, "id", &field("id"))?,
        team: req_team(map, &field("team"))?,
        pos: req_vec3(map, "pos", &field("pos"))?,
    })
}

fn flag(value: &Value, index: usize) -> Result<FlagView, RpcError> {
    let field = |key: &str| format!("flags[{index}].{key}");
    let map = entry(value, &format!("flags[{index}]"))?;
    let base = req_vec3(map, "base", &field("base"))?;
    let carrier = match map.get("carrier") {
        None | Some(Value::Null) => None,
        Some(value) => Some(id_value(value, &field("carrier"))?),
    };
    Ok(FlagView {
        team: req_team(map, &field("team"))?,
        base,
        pos: opt_vec3(map, "pos", &field("pos"), base)?,
        carrier,
        at_base: opt_bool(map, "at_base", &field("at_base"), carrier.is_none())?,
    })
}

fn hill(params: &Value) -> Result<Option<HillView>, RpcError> {
    let map = match params.get("hill") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Object(map)) => map,
        Some(_) => return Err(bad("hill", "`hill` must be an object")),
    };
    let min = req_vec3(map, "min", "hill.min")?;
    let max = req_vec3(map, "max", "hill.max")?;
    if (0..3).any(|axis| min[axis] > max[axis]) {
        return Err(bad("hill", "`hill.min` must not exceed `hill.max` on any axis"));
    }
    let center = opt_vec3(
        map,
        "center",
        "hill.center",
        [
            (min[0] + max[0]) * 0.5,
            (min[1] + max[1]) * 0.5,
            (min[2] + max[2]) * 0.5,
        ],
    )?;
    Ok(Some(HillView { center, min, max }))
}

fn koth_name(intent: KothIntent) -> &'static str {
    match intent {
        KothIntent::Hold => "hold",
        KothIntent::Contest => "contest",
        KothIntent::Rotate => "rotate",
    }
}

fn ctf_name(role: CtfRole) -> &'static str {
    match role {
        CtfRole::Attack => "attack",
        CtfRole::Defend => "defend",
        CtfRole::Escort => "escort",
    }
}

/// `ai.mode_orders`: every living bot's goal order for one mode snapshot (ADR-12576 (1)).
pub fn mode_orders(params: &Value) -> Result<Value, RpcError> {
    let mode = mode(params)?;
    let bots = list(params, "bots", true, MAX_BOTS)?
        .iter()
        .enumerate()
        .map(|(index, value)| bot(value, index))
        .collect::<Result<Vec<_>, _>>()?;
    let mut ids: Vec<u32> = bots.iter().map(|b| b.id).collect();
    ids.sort_unstable();
    if let Some(pair) = ids.windows(2).find(|pair| pair[0] == pair[1]) {
        return Err(bad(
            "bots",
            format!("entity id {} appears twice in `bots`", pair[0]),
        ));
    }
    let contacts = list(params, "contacts", false, MAX_BOTS)?
        .iter()
        .enumerate()
        .map(|(index, value)| contact(value, index))
        .collect::<Result<Vec<_>, _>>()?;
    let mut flags = list(params, "flags", false, MAX_BOTS)?
        .iter()
        .enumerate()
        .map(|(index, value)| flag(value, index))
        .collect::<Result<Vec<_>, _>>()?;
    // `Objectives::flags` is read lowest team first.
    flags.sort_by_key(|f| f.team);
    let pickups = list(params, "pickups", false, MAX_BOTS)?
        .iter()
        .enumerate()
        .map(|(index, value)| vec3(value, &format!("pickups[{index}]")).map(|pos| Pickup { pos }))
        .collect::<Result<Vec<_>, _>>()?;
    let objectives = Objectives {
        hill: hill(params)?,
        flags,
        tick: opt_u64(params, "tick")?,
        world_seed: opt_u64(params, "world_seed")?,
    };
    if mode == ModeKind::Koth && objectives.hill.is_none() {
        return Err(bad("hill", "`hill` is required when `mode` is \"koth\""));
    }
    let orders: Vec<Value> = detsim_mode_orders(mode, &bots, &contacts, &objectives, &pickups)
        .into_iter()
        .map(|(id, order)| {
            json!({
                "id": id,
                "goal": order.goal,
                "focus_enemy": order.focus_enemy,
                "koth": order.koth.map(koth_name),
                "ctf": order.ctf.map(ctf_name),
            })
        })
        .collect();
    let skipped: Vec<u32> = {
        let mut dead: Vec<u32> = bots.iter().filter(|b| b.hull_pct <= 0.0).map(|b| b.id).collect();
        dead.sort_unstable();
        dead
    };
    Ok(json!({
        "mode": params.get("mode").cloned().unwrap_or(Value::Null),
        "orders": orders,
        "dead": skipped,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(error: &RpcError) -> Option<&str> {
        error.data.as_ref()?.get("code")?.as_str()
    }

    fn field(error: &RpcError) -> Option<&str> {
        error.data.as_ref()?.get("field")?.as_str()
    }

    fn squad() -> Value {
        json!({
            "units": [
                { "id": 1, "team": 1, "pos": [0.0, 0.0, 0.0], "is_commander": true },
                { "id": 7, "team": 1, "pos": [5.0, 0.0, -20.0] },
                { "id": 4, "team": 1, "pos": [-5.0, 0.0, -20.0], "hull_pct": 0.1 },
                { "id": 9, "team": 2, "pos": [0.0, 0.0, 120.0] }
            ]
        })
    }

    #[test]
    fn a_follow_order_answers_the_detsim_slots_in_sorted_id_order() {
        let params = json!({
            "world": squad(),
            "command": { "kind": "follow", "leader": 1, "formation": "line" },
            "units": [7, 4]
        });
        let out = wingman_plan(&params).expect("plan");
        let plans = out["plans"].as_array().expect("plans");
        assert_eq!(plans.len(), 2);
        assert_eq!(plans[0]["id"], 4);
        assert_eq!(plans[0]["slot"], 0);
        assert_eq!(plans[1]["id"], 7);
        assert_eq!(plans[1]["slot"], 1);
        for (index, plan) in plans.iter().enumerate() {
            let slot = regia_detsim::ai::wingman_slot(WingmanFormation::Line, index, [0.0; 3], 0.0, false);
            let point: Vec<f32> = plan["steer"]["point"]
                .as_array()
                .expect("point")
                .iter()
                .map(|v| v.as_f64().expect("number") as f32)
                .collect();
            assert_eq!(point, slot.to_vec());
            assert_eq!(plan["fire"], "weapons_free");
            assert_eq!(plan["callout"], "ack");
            assert_eq!(plan["option_bias"], "regroup");
        }
        assert_eq!(plans[0]["report"], "hull_critical");
        assert_eq!(plans[1]["report"], Value::Null);
        assert_eq!(out["missing"], json!([]));
    }

    #[test]
    fn the_same_ids_in_any_order_answer_the_same_plans() {
        let a = json!({ "world": squad(), "command": { "kind": "flank", "leader": 1 }, "units": [4, 7] });
        let b = json!({ "world": squad(), "command": { "kind": "flank", "leader": 1 }, "units": [7, 4, 7] });
        assert_eq!(wingman_plan(&a).expect("a"), wingman_plan(&b).expect("b"));
    }

    #[test]
    fn attack_target_gates_fire_on_the_target_and_names_missing_ids() {
        let params = json!({
            "world": squad(),
            "command": { "kind": "attack_target", "target": 9 },
            "units": [7, 50]
        });
        let out = wingman_plan(&params).expect("plan");
        assert_eq!(out["plans"][0]["fire"], "target_only");
        assert_eq!(out["plans"][0]["fire_target"], 9);
        assert_eq!(out["plans"][0]["callout"], "engaging");
        assert_eq!(out["plans"][0]["option_bias"], "focus_fire");
        assert_eq!(out["missing"], json!([50]));
    }

    #[test]
    fn escort_commander_resolves_the_commander_and_stance_hold_fire_ceases_fire() {
        let escort = json!({ "world": squad(), "command": { "kind": "escort_commander" }, "units": [7] });
        let out = wingman_plan(&escort).expect("escort");
        assert_eq!(out["plans"][0]["option_bias"], "escort");
        let hold = json!({
            "world": squad(),
            "command": { "kind": "stance", "stance": "hold_fire" },
            "units": [7]
        });
        let out = wingman_plan(&hold).expect("stance");
        assert_eq!(out["plans"][0]["fire"], "cease_fire");
        assert_eq!(out["plans"][0]["steer"], Value::Null);
        assert_eq!(out["stance"], "hold_fire");
    }

    #[test]
    fn an_unknown_command_kind_is_unknown_command_with_the_known_list() {
        let params = json!({ "world": squad(), "command": { "kind": "dance" }, "units": [7] });
        let error = wingman_plan(&params).expect_err("unknown");
        assert_eq!(code(&error), Some("unknown_command"));
        let known = error.data.as_ref().and_then(|d| d.get("known")).expect("known");
        assert_eq!(known.as_array().map(Vec::len), Some(COMMAND_KINDS.len()));
    }

    #[test]
    fn bad_fields_name_the_field() {
        let cases = [
            (json!({ "command": { "kind": "retreat" }, "units": [] }), "world"),
            (
                json!({ "world": { "units": [{ "id": 1, "team": 1 }] }, "command": { "kind": "retreat" }, "units": [] }),
                "world.units[0].pos",
            ),
            (
                json!({ "world": { "units": [{ "id": 1, "team": 1, "pos": [0, 0, 0], "hull_pct": 2.0 }] },
                        "command": { "kind": "retreat" }, "units": [] }),
                "world.units[0].hull_pct",
            ),
            (
                json!({ "world": { "units": [{ "id": 1, "team": 1, "pos": [0, 0, 0] }, { "id": 1, "team": 1, "pos": [1, 0, 0] }] },
                        "command": { "kind": "retreat" }, "units": [] }),
                "world.units",
            ),
            (
                json!({ "world": squad(), "command": { "kind": "follow", "leader": 1, "formation": "blob" }, "units": [7] }),
                "command.formation",
            ),
            (
                json!({ "world": squad(), "command": { "kind": "follow" }, "units": [7] }),
                "command.leader",
            ),
            (
                json!({ "world": squad(), "command": { "kind": "retreat" } }),
                "units",
            ),
            (
                json!({ "world": squad(), "command": { "kind": "retreat" }, "units": [-1] }),
                "units[0]",
            ),
        ];
        for (params, expected) in cases {
            let error = wingman_plan(&params).expect_err(expected);
            assert_eq!(code(&error), Some("bad_params"), "{expected}");
            assert_eq!(field(&error), Some(expected));
        }
    }

    fn ctf_params() -> Value {
        json!({
            "mode": "ctf",
            "bots": [
                { "id": 3, "team": 1, "pos": [0.0, 0.0, 0.0] },
                { "id": 2, "team": 1, "pos": [2.0, 0.0, 0.0] },
                { "id": 5, "team": 1, "pos": [4.0, 0.0, 0.0] },
                { "id": 8, "team": 2, "pos": [0.0, 0.0, 100.0] },
                { "id": 6, "team": 2, "pos": [0.0, 0.0, 98.0], "hull_pct": 0.0 }
            ],
            "contacts": [{ "id": 8, "team": 2, "pos": [0.0, 0.0, 100.0] }],
            "flags": [
                { "team": 2, "base": [0.0, 0.0, 110.0] },
                { "team": 1, "base": [0.0, 0.0, -10.0] }
            ]
        })
    }

    #[test]
    fn mode_orders_answers_the_detsim_orders_for_living_bots_in_id_order() {
        let params = ctf_params();
        let out = mode_orders(&params).expect("orders");
        let orders = out["orders"].as_array().expect("orders");
        let ids: Vec<u64> = orders.iter().filter_map(|o| o["id"].as_u64()).collect();
        assert_eq!(ids, vec![2, 3, 5, 8]);
        assert_eq!(out["dead"], json!([6]));
        let bots = [
            BotBody {
                id: 3,
                team: 1,
                pos: [0.0, 0.0, 0.0],
                hull_pct: 1.0,
                level: AiLevel::Medium,
                carrying_flag: false,
            },
            BotBody {
                id: 2,
                team: 1,
                pos: [2.0, 0.0, 0.0],
                hull_pct: 1.0,
                level: AiLevel::Medium,
                carrying_flag: false,
            },
            BotBody {
                id: 5,
                team: 1,
                pos: [4.0, 0.0, 0.0],
                hull_pct: 1.0,
                level: AiLevel::Medium,
                carrying_flag: false,
            },
            BotBody {
                id: 8,
                team: 2,
                pos: [0.0, 0.0, 100.0],
                hull_pct: 1.0,
                level: AiLevel::Medium,
                carrying_flag: false,
            },
            BotBody {
                id: 6,
                team: 2,
                pos: [0.0, 0.0, 98.0],
                hull_pct: 0.0,
                level: AiLevel::Medium,
                carrying_flag: false,
            },
        ];
        let flags = vec![
            FlagView {
                team: 1,
                base: [0.0, 0.0, -10.0],
                pos: [0.0, 0.0, -10.0],
                carrier: None,
                at_base: true,
            },
            FlagView {
                team: 2,
                base: [0.0, 0.0, 110.0],
                pos: [0.0, 0.0, 110.0],
                carrier: None,
                at_base: true,
            },
        ];
        let objectives = Objectives {
            hill: None,
            flags,
            tick: 0,
            world_seed: 0,
        };
        let contacts = [EnemySight {
            id: 8,
            team: 2,
            pos: [0.0, 0.0, 100.0],
        }];
        let expected = detsim_mode_orders(ModeKind::Ctf, &bots, &contacts, &objectives, &[]);
        assert_eq!(expected.len(), orders.len());
        for ((id, order), got) in expected.iter().zip(orders) {
            assert_eq!(got["id"], json!(id));
            assert_eq!(got["goal"], json!(order.goal));
            assert_eq!(got["focus_enemy"], json!(order.focus_enemy));
            assert_eq!(got["ctf"], json!(order.ctf.map(ctf_name)));
        }
        assert!(orders.iter().all(|o| o["ctf"].is_string()));
    }

    #[test]
    fn mode_orders_rejects_bad_fields_and_koth_without_a_hill() {
        let cases = [
            (json!({ "mode": "golf", "bots": [] }), "mode"),
            (json!({ "mode": "ffa" }), "bots"),
            (json!({ "mode": "koth", "bots": [] }), "hill"),
            (
                json!({ "mode": "ffa", "bots": [{ "id": 1, "team": 1, "pos": [0, 0, 0], "level": "godlike" }] }),
                "bots[0].level",
            ),
            (
                json!({ "mode": "ffa", "bots": [{ "id": 1, "team": 1, "pos": [0, 0, 0] }, { "id": 1, "team": 2, "pos": [0, 0, 0] }] }),
                "bots",
            ),
            (
                json!({ "mode": "koth", "bots": [], "hill": { "min": [1, 0, 0], "max": [0, 1, 1] } }),
                "hill",
            ),
            (
                json!({ "mode": "ffa", "bots": [], "pickups": [[0, 0]] }),
                "pickups[0]",
            ),
        ];
        for (params, expected) in cases {
            let error = mode_orders(&params).expect_err(expected);
            assert_eq!(code(&error), Some("bad_params"), "{expected}");
            assert_eq!(field(&error), Some(expected));
        }
    }

    #[test]
    fn required_team_and_mode_preserve_field_errors_for_invalid_json_types() {
        for value in [
            Value::Null,
            json!(true),
            json!("1"),
            json!(-1),
            json!(256),
            json!(1.5),
        ] {
            let params = json!({"team": value});
            let error =
                req_team(params.as_object().expect("object"), "bots[0].team").expect_err("invalid team");
            assert_eq!(code(&error), Some("bad_params"));
            assert_eq!(field(&error), Some("bots[0].team"));
        }
        for value in [Value::Null, json!(true), json!(1), json!([]), json!({})] {
            let error = mode(&json!({"mode": value})).expect_err("invalid mode");
            assert_eq!(code(&error), Some("bad_params"));
            assert_eq!(field(&error), Some("mode"));
        }
        for team in [0, 255] {
            let params = json!({"team": team});
            assert_eq!(
                req_team(params.as_object().expect("object"), "team").expect("team"),
                team
            );
        }
    }

    #[test]
    fn koth_bots_take_a_hill_intent() {
        let params = json!({
            "mode": "koth",
            "bots": [
                { "id": 1, "team": 1, "pos": [0.0, 0.0, 0.0] },
                { "id": 2, "team": 2, "pos": [50.0, 0.0, 0.0] }
            ],
            "contacts": [],
            "hill": { "min": [20.0, -5.0, -5.0], "max": [30.0, 5.0, 5.0] }
        });
        let out = mode_orders(&params).expect("koth");
        let orders = out["orders"].as_array().expect("orders");
        assert_eq!(orders.len(), 2);
        assert!(orders.iter().all(|o| o["koth"].is_string()));
    }

    #[test]
    fn snapshot_caps_accept_256_and_reject_257_before_planning() {
        let units: Vec<Value> = (0..MAX_UNITS)
            .map(|id| json!({ "id": id, "team": 1, "pos": [0, 0, 0] }))
            .collect();
        let mut params = json!({
            "world": { "units": units },
            "command": { "kind": "cease_fire" },
            "units": (0..MAX_UNITS).collect::<Vec<_>>()
        });
        assert_eq!(
            wingman_plan(&params).expect("at cap")["plans"]
                .as_array()
                .expect("plans")
                .len(),
            MAX_UNITS
        );
        params["units"]
            .as_array_mut()
            .expect("ids")
            .push(json!(MAX_UNITS));
        let error = wingman_plan(&params).expect_err("too many ids");
        assert_eq!(field(&error), Some("units"));
        params["units"] = json!([]);
        params["world"]["units"]
            .as_array_mut()
            .expect("units")
            .push(json!({ "id": MAX_UNITS, "team": 1, "pos": [0, 0, 0] }));
        let error = wingman_plan(&params).expect_err("too many snapshot units");
        assert_eq!(field(&error), Some("world.units"));

        let entries: Vec<Value> = (0..MAX_BOTS)
            .map(|id| json!({ "id": id, "team": 1, "pos": [0, 0, 0] }))
            .collect();
        let params = json!({ "mode": "ffa", "bots": entries });
        assert_eq!(
            mode_orders(&params).expect("at cap")["orders"]
                .as_array()
                .expect("orders")
                .len(),
            MAX_BOTS
        );
        for key in ["bots", "contacts", "flags", "pickups"] {
            let mut oversized = params.clone();
            oversized[key] = json!(vec![Value::Null; MAX_BOTS + 1]);
            let error = mode_orders(&oversized).expect_err("too many entries");
            assert_eq!(code(&error), Some("bad_params"));
            assert_eq!(field(&error), Some(key));
        }
    }

    #[test]
    fn numbers_that_overflow_f32_are_bad_params() {
        let params = json!({
            "world": { "units": [{ "id": 1, "team": 1, "pos": [1e100, 0, 0] }] },
            "command": { "kind": "hold" }, "units": [1]
        });
        let error = wingman_plan(&params).expect_err("overflow");
        assert_eq!(code(&error), Some("bad_params"));
        assert_eq!(field(&error), Some("world.units[0].pos"));
        let error = mode_orders(&json!({
            "mode": "ffa", "bots": [], "contacts": [{ "id": 1, "team": 1, "pos": [0, 1e100, 0] }]
        }))
        .expect_err("overflow");
        assert_eq!(code(&error), Some("bad_params"));
        assert_eq!(field(&error), Some("contacts[0].pos"));
    }
}
