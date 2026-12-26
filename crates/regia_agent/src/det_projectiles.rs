// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol surface of the lockstep projectiles and the aim solver (ADR-8509,
//! `book/agents/det-projectiles.md`).
//!
//! - `detsim.projectile_simulate` flies one projectile of the given kind on the given world from a
//!   launch, against an optional reference geometry (ground, planes, boxes, body spheres), for a
//!   number of ticks, and answers the sampled path and the impact. Stateless: nothing is stored.
//! - `detsim.aim_solve` answers the drag-free launch angles for a target and, with `drag: true`, the
//!   pitch that hits it with the projectile's drag (a fixed number of secant steps).
//!
//! - `detsim.projectile_penetrate` flies one projectile like `detsim.projectile_simulate` with the
//!   penetration and ricochet rules (`rules`) and an armor per shape (ADR-10747), and answers the
//!   ricochets and penetrations as `events` besides the path and the impact.
//!
//! All three run `regia_detsim` code, the same functions a lockstep game calls, so two calls with the
//! same parameters answer the same numbers on every host. Error codes: `bad_params` (a field is
//! missing, has the wrong shape, or a projectile or world number is invalid; `data.field` names it)
//! and `steps_limit` (too many ticks, samples, iterations or probe ticks).

use regia_detsim::aim::{self, AimArc, DragAim};
use regia_detsim::ballistic::{LowG, map_g};
use regia_detsim::projectile::{
    self, Armor, ArmoredScan, BounceContact, ContactEvent, HitBox, HitPlane, HitSphere, HitTarget, Impact,
    LinearScanHits, PenetrationParams, ProjectileParams, ProjectileState,
};
use regia_detsim::site_physics::WorldPhysics;
use regia_detsim::tick::TickRate;
use serde_json::{Map, Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

/// Most ticks one `detsim.projectile_simulate` call flies (10 minutes at 60 Hz).
pub const MAX_STEPS: u64 = 36_000;
/// Most path samples one call answers.
pub const MAX_SAMPLES: u64 = 4_096;
/// Most secant iterations of `detsim.aim_solve`.
pub const MAX_ITERATIONS: u64 = 32;
/// Most shapes of one kind in a call's geometry.
pub const MAX_SHAPES: usize = 256;

fn bad(field: &str, message: impl Into<String>) -> RpcError {
    let mut error = RpcError::new(
        INVALID_PARAMS,
        "bad_params",
        message,
        "see book/agents/det-projectiles.md for the fields and their valid ranges",
    );
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("field".into(), Value::String(field.into()));
    }
    error
}

fn steps_limit(message: impl Into<String>) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "steps_limit",
        message,
        "fly fewer ticks (at most 36000), sample less often (at most 4096 samples), or ask for fewer \
         iterations (at most 32); see book/agents/det-projectiles.md",
    )
}

fn object<'a>(params: &'a Value, key: &str) -> Result<Option<&'a Map<String, Value>>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(map)) => Ok(Some(map)),
        Some(_) => Err(bad(key, format!("`{key}` must be an object"))),
    }
}

fn number(map: &Map<String, Value>, field: &str, key: &str, default: f32) -> Result<f32, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => {
            let n = value
                .as_f64()
                .ok_or_else(|| bad(field, format!("`{field}` must be a number")))?;
            let n = n as f32;
            if n.is_finite() {
                Ok(n)
            } else {
                Err(bad(field, format!("`{field}` must be a finite number")))
            }
        }
    }
}

fn vec3(value: Option<&Value>, field: &str) -> Result<Option<[f32; 3]>, RpcError> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let items = value
        .as_array()
        .filter(|a| a.len() == 3)
        .ok_or_else(|| bad(field, format!("`{field}` must be [x, y, z]")))?;
    let mut out = [0.0_f32; 3];
    for (slot, item) in out.iter_mut().zip(items) {
        let n = item.as_f64().map(|n| n as f32).filter(|n| n.is_finite());
        *slot = n.ok_or_else(|| bad(field, format!("`{field}` must hold three finite numbers")))?;
    }
    Ok(Some(out))
}

fn count(params: &Value, key: &str, default: u64) -> Result<u64, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value
            .as_u64()
            .ok_or_else(|| bad(key, format!("`{key}` must be a non-negative integer"))),
    }
}

/// The projectile kind from `params.params` (missing fields: [`ProjectileParams::DEFAULT`]),
/// validated.
fn projectile_params(params: &Value) -> Result<ProjectileParams, RpcError> {
    let Some(map) = object(params, "params")? else {
        return Ok(ProjectileParams::DEFAULT);
    };
    let d = ProjectileParams::DEFAULT;
    let field = |key: &str, default: f32| number(map, key, key, default);
    let fuse_s = match map.get("fuse_s") {
        None | Some(Value::Null) => None,
        Some(_) => Some(number(map, "fuse_s", "fuse_s", 0.0)?),
    };
    let max_bounces = match map.get("max_bounces") {
        None | Some(Value::Null) => d.max_bounces,
        Some(value) => value
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .ok_or_else(|| bad("max_bounces", "`max_bounces` must be an integer 0..=65535"))?,
    };
    let contact = match map.get("contact") {
        None | Some(Value::Null) => d.contact,
        Some(v) => match v.as_str() {
            Some("stop_at_contact") => BounceContact::StopAtContact,
            Some("snap_at_tick_end") => BounceContact::SnapAtTickEnd,
            Some("carry_remainder") => BounceContact::CarryRemainder,
            _ => {
                return Err(bad(
                    "contact",
                    "`contact` must be \"stop_at_contact\", \"snap_at_tick_end\" or \"carry_remainder\"",
                ));
            }
        },
    };
    let p = ProjectileParams {
        gravity_scale: field("gravity_scale", d.gravity_scale)?,
        drag_per_m: field("drag_per_m", d.drag_per_m)?,
        linear_drag_per_s: field("linear_drag_per_s", d.linear_drag_per_s)?,
        wind_response: field("wind_response", d.wind_response)?,
        radius_m: field("radius_m", d.radius_m)?,
        lifetime_s: field("lifetime_s", d.lifetime_s)?,
        max_range_m: field("max_range_m", d.max_range_m)?,
        fuse_s,
        restitution: field("restitution", d.restitution)?,
        friction: field("friction", d.friction)?,
        max_bounces,
        stop_speed_m_s: field("stop_speed_m_s", d.stop_speed_m_s)?,
        contact,
    };
    p.validate().map_err(|e| {
        let mut error = bad(e.field, format!("[{}] {e}", e.kind.code()));
        if let Some(Value::Object(data)) = error.data.as_mut() {
            data.insert("kind".into(), Value::String(e.kind.code().into()));
        }
        error
    })?;
    Ok(p)
}

/// The world from `params.world` (missing fields: [`WorldPhysics::EARTH`]), validated.
fn world(params: &Value) -> Result<WorldPhysics, RpcError> {
    let Some(map) = object(params, "world")? else {
        return Ok(WorldPhysics::EARTH);
    };
    let e = WorldPhysics::EARTH;
    let vacuum = match map.get("vacuum") {
        None | Some(Value::Null) => e.vacuum,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| bad("world.vacuum", "`world.vacuum` must be a boolean"))?,
    };
    let low_g = match map.get("low_g") {
        None | Some(Value::Null) => e.low_g,
        Some(Value::String(word)) if word == "governor" => LowG::Governor,
        Some(Value::String(word)) if word == "physical" => LowG::Physical,
        Some(other) => {
            return Err(bad(
                "world.low_g",
                format!("`world.low_g` is \"governor\" or \"physical\", not {other}"),
            ));
        }
    };
    let w = WorldPhysics {
        gravity_m_s2: number(map, "world.gravity_m_s2", "gravity_m_s2", e.gravity_m_s2)?,
        air_density_kg_m3: number(
            map,
            "world.air_density_kg_m3",
            "air_density_kg_m3",
            e.air_density_kg_m3,
        )?,
        vacuum,
        low_g,
    };
    w.validate()
        .map_err(|err| bad(&format!("world.{}", err.field), err.to_string()))?;
    Ok(w)
}

fn rate(params: &Value) -> Result<TickRate, RpcError> {
    let hz = count(params, "rate_hz", 60)?;
    u32::try_from(hz)
        .ok()
        .filter(|hz| (1..=1000).contains(hz))
        .and_then(TickRate::new)
        .ok_or_else(|| bad("rate_hz", "`rate_hz` must be 1..=1000"))
}

fn shapes<'a>(map: &'a Map<String, Value>, key: &str) -> Result<&'a [Value], RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(&[]),
        Some(Value::Array(items)) if items.len() <= MAX_SHAPES => Ok(items),
        Some(_) => Err(bad(
            &format!("geometry.{key}"),
            format!("`geometry.{key}` must be an array of at most {MAX_SHAPES} shapes"),
        )),
    }
}

/// The reference geometry from `params.geometry`.
fn geometry(params: &Value) -> Result<LinearScanHits, RpcError> {
    armored_geometry(params, false).map(|scan| scan.shapes)
}

/// A shape's optional `armor` object (absent or null: solid).
fn armor_of(shape: &Value, field: &str) -> Result<Option<Armor>, RpcError> {
    let map = match shape.get("armor") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Object(map)) => map,
        Some(_) => return Err(bad(field, format!("`{field}` must be an object"))),
    };
    let thickness_field = format!("{field}.thickness_m");
    let thickness_m = number(map, &thickness_field, "thickness_m", 0.0)?;
    let resistance = number(map, &format!("{field}.resistance"), "resistance", 1.0)?;
    let ricochet = match map.get("ricochet") {
        None | Some(Value::Null) => true,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| bad(&format!("{field}.ricochet"), "`ricochet` must be a boolean"))?,
    };
    let armor = Armor {
        thickness_m,
        resistance,
        ricochet,
    };
    armor.validate().map_err(|e| {
        let name = format!("{field}.{}", e.field);
        let mut error = bad(&name, format!("[{}] {e}", e.kind.code()));
        if let Some(Value::Object(data)) = error.data.as_mut() {
            data.insert("kind".into(), Value::String(e.kind.code().into()));
        }
        error
    })?;
    Ok(Some(armor))
}

/// The reference geometry from `params.geometry`, with each shape's optional `armor` when
/// `read_armor` (`detsim.projectile_simulate` ignores the key, as before).
fn armored_geometry(params: &Value, read_armor: bool) -> Result<ArmoredScan, RpcError> {
    let armor_of = |shape: &Value, field: &str| {
        if read_armor {
            armor_of(shape, field)
        } else {
            Ok(None)
        }
    };
    let mut scan = ArmoredScan::default();
    let Some(map) = object(params, "geometry")? else {
        return Ok(scan);
    };
    if map.get("ground_y").is_some_and(|v| !v.is_null()) {
        scan.shapes.planes.push(HitPlane::ground(number(
            map,
            "geometry.ground_y",
            "ground_y",
            0.0,
        )?));
        scan.plane_armor.push(None);
    }
    for plane in shapes(map, "planes")? {
        let normal = vec3(plane.get("normal"), "geometry.planes.normal")?
            .ok_or_else(|| bad("geometry.planes.normal", "a plane needs `normal`"))?;
        let len =
            regia_detsim::math::sqrt(normal[0] * normal[0] + normal[1] * normal[1] + normal[2] * normal[2]);
        if len < 1.0e-6 {
            return Err(bad(
                "geometry.planes.normal",
                "a plane's `normal` must not be zero",
            ));
        }
        let offset = plane
            .as_object()
            .map_or(Ok(0.0), |p| number(p, "geometry.planes.offset", "offset", 0.0))?;
        scan.shapes.planes.push(HitPlane {
            normal: [normal[0] / len, normal[1] / len, normal[2] / len],
            offset,
        });
        scan.plane_armor.push(armor_of(plane, "geometry.planes.armor")?);
    }
    for b in shapes(map, "boxes")? {
        let min = vec3(b.get("min"), "geometry.boxes.min")?;
        let max = vec3(b.get("max"), "geometry.boxes.max")?;
        let (Some(min), Some(max)) = (min, max) else {
            return Err(bad("geometry.boxes", "a box needs `min` and `max`"));
        };
        scan.shapes.boxes.push(HitBox { min, max });
        scan.box_armor.push(armor_of(b, "geometry.boxes.armor")?);
    }
    for s in shapes(map, "spheres")? {
        let center = vec3(s.get("center"), "geometry.spheres.center")?
            .ok_or_else(|| bad("geometry.spheres.center", "a sphere needs `center`"))?;
        let fields = s
            .as_object()
            .ok_or_else(|| bad("geometry.spheres", "a sphere is an object"))?;
        let radius_m = number(fields, "geometry.spheres.radius_m", "radius_m", 0.5)?;
        let body = fields
            .get("body")
            .and_then(Value::as_u64)
            .and_then(|b| u32::try_from(b).ok())
            .ok_or_else(|| bad("geometry.spheres.body", "a sphere needs `body`, an integer id"))?;
        scan.shapes.spheres.push(HitSphere {
            center,
            radius_m,
            body,
        });
        scan.sphere_armor.push(armor_of(s, "geometry.spheres.armor")?);
    }
    Ok(scan)
}

/// The penetration and ricochet rules from `params.rules` (missing fields: [`PenetrationParams::NONE`]),
/// validated.
fn penetration_rules(params: &Value) -> Result<PenetrationParams, RpcError> {
    let Some(map) = object(params, "rules")? else {
        return Ok(PenetrationParams::NONE);
    };
    let d = PenetrationParams::NONE;
    let field = |key: &str, default: f32| number(map, &format!("rules.{key}"), key, default);
    let max_ricochets = match map.get("max_ricochets") {
        None | Some(Value::Null) => d.max_ricochets,
        Some(value) => value
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .ok_or_else(|| {
                bad(
                    "rules.max_ricochets",
                    "`rules.max_ricochets` must be an integer 0..=65535",
                )
            })?,
    };
    let rules = PenetrationParams {
        penetration_m: field("penetration_m", d.penetration_m)?,
        ref_speed_m_s: field("ref_speed_m_s", d.ref_speed_m_s)?,
        ricochet_angle_deg: field("ricochet_angle_deg", d.ricochet_angle_deg)?,
        ricochet_restitution: field("ricochet_restitution", d.ricochet_restitution)?,
        ricochet_friction: field("ricochet_friction", d.ricochet_friction)?,
        max_ricochets,
    };
    rules.validate().map_err(|e| {
        let mut error = bad(&format!("rules.{}", e.field), format!("[{}] {e}", e.kind.code()));
        if let Some(Value::Object(data)) = error.data.as_mut() {
            data.insert("kind".into(), Value::String(e.kind.code().into()));
        }
        error
    })?;
    Ok(rules)
}

fn event_json(event: &ContactEvent, tick: u64) -> Value {
    json!({
        "tick": tick,
        "kind": event.kind.name(),
        "point": event.point,
        "normal": event.normal,
        "target": target_json(Some(event.target)),
        "speed_in": event.speed_in,
        "speed_out": event.speed_out,
        "exit": event.exit,
        "velocity_out": event.velocity_out,
    })
}

fn target_json(target: Option<HitTarget>) -> Value {
    match target {
        None => Value::Null,
        Some(HitTarget::World) => json!("world"),
        Some(HitTarget::Body(body)) => json!({ "body": body }),
    }
}

fn impact_json(impact: &Impact, tick: u64) -> Value {
    json!({
        "tick": tick,
        "reason": impact.reason.name(),
        "point": impact.point,
        "normal": impact.normal,
        "target": target_json(impact.target),
        "speed": impact.speed,
        "age_ticks": impact.age_ticks,
    })
}

/// `detsim.projectile_simulate`: fly one projectile and answer its sampled path and its impact.
pub fn projectile_simulate(params: &Value) -> Result<Value, RpcError> {
    let kind = projectile_params(params)?;
    let world = world(params)?;
    let dt = rate(params)?.dt();
    let launch = object(params, "launch")?.ok_or_else(|| bad("launch", "`launch` {pos, vel} is required"))?;
    let pos = vec3(launch.get("pos"), "launch.pos")?.unwrap_or([0.0; 3]);
    let vel = vec3(launch.get("vel"), "launch.vel")?
        .ok_or_else(|| bad("launch.vel", "`launch.vel` [x, y, z] is required"))?;
    let owner = match launch.get("owner") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_u64()
                .and_then(|o| u32::try_from(o).ok())
                .ok_or_else(|| bad("launch.owner", "`launch.owner` must be a body id"))?,
        ),
    };
    let wind = vec3(params.get("wind"), "wind")?.unwrap_or([0.0; 3]);
    let steps = count(params, "steps", 600)?;
    let every = count(params, "sample_every", 1)?.max(1);
    if steps == 0 || steps > MAX_STEPS {
        return Err(steps_limit(format!(
            "`steps` is {steps}; fly 1..={MAX_STEPS} ticks"
        )));
    }
    if steps / every > MAX_SAMPLES {
        return Err(steps_limit(format!(
            "{steps} ticks sampled every {every} is more than {MAX_SAMPLES} samples; raise `sample_every`"
        )));
    }
    let mut hits = geometry(params)?;
    let mut state = ProjectileState::launch(pos, vel, owner);
    let mut samples = Vec::new();
    let mut impact = Value::Null;
    let mut ticks = 0_u64;
    for tick in 1..=steps {
        let ended = projectile::step(&kind, &world, wind, &mut state, dt, &mut hits);
        ticks = tick;
        if tick.is_multiple_of(every) || ended.is_some() || tick == steps {
            samples.push(json!({
                "tick": tick,
                "pos": state.pos,
                "vel": state.vel,
                "bounces": state.bounces,
                "resting": state.resting,
            }));
        }
        if let Some(end) = ended {
            impact = impact_json(&end, tick);
            break;
        }
    }
    Ok(json!({
        "ticks": ticks,
        "dt": dt,
        "alive": state.alive,
        "travelled_m": state.travelled_m,
        "samples": samples,
        "impact": impact,
    }))
}

/// The launch, wind, tick count and sample spacing shared by the two flight methods.
struct Flight {
    state: ProjectileState,
    wind: [f32; 3],
    steps: u64,
    every: u64,
}

fn flight(params: &Value) -> Result<Flight, RpcError> {
    let launch = object(params, "launch")?.ok_or_else(|| bad("launch", "`launch` {pos, vel} is required"))?;
    let pos = vec3(launch.get("pos"), "launch.pos")?.unwrap_or([0.0; 3]);
    let vel = vec3(launch.get("vel"), "launch.vel")?
        .ok_or_else(|| bad("launch.vel", "`launch.vel` [x, y, z] is required"))?;
    let owner = match launch.get("owner") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_u64()
                .and_then(|o| u32::try_from(o).ok())
                .ok_or_else(|| bad("launch.owner", "`launch.owner` must be a body id"))?,
        ),
    };
    let wind = vec3(params.get("wind"), "wind")?.unwrap_or([0.0; 3]);
    let steps = count(params, "steps", 600)?;
    let every = count(params, "sample_every", 1)?.max(1);
    if steps == 0 || steps > MAX_STEPS {
        return Err(steps_limit(format!(
            "`steps` is {steps}; fly 1..={MAX_STEPS} ticks"
        )));
    }
    if steps / every > MAX_SAMPLES {
        return Err(steps_limit(format!(
            "{steps} ticks sampled every {every} is more than {MAX_SAMPLES} samples; raise `sample_every`"
        )));
    }
    Ok(Flight {
        state: ProjectileState::launch(pos, vel, owner),
        wind,
        steps,
        every,
    })
}

/// `detsim.projectile_penetrate`: fly one projectile with the penetration and ricochet rules and
/// answer its path, its ricochets and penetrations, and its impact (ADR-10747).
pub fn projectile_penetrate(params: &Value) -> Result<Value, RpcError> {
    projectile_penetrate_inner(params).map_err(|mut error| {
        // Shared parsers also serve the older method; give this call its own guide page.
        if let Some(Value::String(hint)) = error.data.as_mut().and_then(|data| data.get_mut("hint")) {
            *hint = hint.replace(
                "book/agents/det-projectiles.md",
                "book/agents/det-penetration-hull-contact.md",
            );
        }
        error
    })
}

fn projectile_penetrate_inner(params: &Value) -> Result<Value, RpcError> {
    let kind = projectile_params(params)?;
    let rules = penetration_rules(params)?;
    let world = world(params)?;
    let dt = rate(params)?.dt();
    let Flight {
        mut state,
        wind,
        steps,
        every,
    } = flight(params)?;
    let mut hits = armored_geometry(params, true)?;
    let mut samples = Vec::new();
    let mut events = Vec::new();
    let mut impact = Value::Null;
    let mut ticks = 0_u64;
    for tick in 1..=steps {
        let out = projectile::step_armored(&kind, &rules, &world, wind, &mut state, dt, &mut hits);
        ticks = tick;
        if let Some(event) = &out.event {
            events.push(event_json(event, tick));
        }
        if tick.is_multiple_of(every) || out.impact.is_some() || out.event.is_some() || tick == steps {
            // Events, impacts and the final tick can add samples between grid ticks.
            if samples.len() >= MAX_SAMPLES as usize {
                return Err(steps_limit(format!(
                    "the path exceeds {MAX_SAMPLES} samples at tick {tick}, including event ticks"
                )));
            }
            samples.push(json!({
                "tick": tick,
                "pos": state.pos,
                "vel": state.vel,
                "bounces": state.bounces,
                "resting": state.resting,
            }));
        }
        if let Some(end) = out.impact {
            impact = impact_json(&end, tick);
            break;
        }
    }
    Ok(json!({
        "ticks": ticks,
        "dt": dt,
        "alive": state.alive,
        "travelled_m": state.travelled_m,
        "samples": samples,
        "events": events,
        "impact": impact,
    }))
}

/// `detsim.aim_solve`: the drag-free launch angles for `delta`, and with `drag: true` the pitch
/// that hits it with the projectile's drag.
pub fn aim_solve(params: &Value) -> Result<Value, RpcError> {
    let kind = projectile_params(params)?;
    let world = world(params)?;
    let delta =
        vec3(params.get("delta"), "delta")?.ok_or_else(|| bad("delta", "`delta` [x, y, z] is required"))?;
    let speed_error = || bad("speed", "`speed` must be a positive number (m/s)");
    let speed = params
        .get("speed")
        .and_then(Value::as_f64)
        .ok_or_else(speed_error)? as f32;
    if !speed.is_finite() || speed <= 0.0 {
        return Err(speed_error());
    }
    // A wrong JSON type is refused like a wrong word (ADR-2622), never read as the default.
    let arc = match params.get("arc") {
        None | Some(Value::Null) => AimArc::Low,
        Some(Value::String(word)) if word == "low" => AimArc::Low,
        Some(Value::String(word)) if word == "high" => AimArc::High,
        Some(other) => return Err(bad("arc", format!("`arc` is \"low\" or \"high\", not {other}"))),
    };
    let drag = match params.get("drag") {
        None | Some(Value::Null) => false,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| bad("drag", "`drag` must be a boolean"))?,
    };
    let iterations = count(params, "iterations", 8)?;
    if iterations > MAX_ITERATIONS {
        return Err(steps_limit(format!(
            "`iterations` is {iterations}; at most {MAX_ITERATIONS}"
        )));
    }
    let max_ticks = count(params, "max_ticks", 3600)?;
    if max_ticks == 0 || max_ticks > MAX_STEPS {
        return Err(steps_limit(format!(
            "`max_ticks` is {max_ticks}; 1..={MAX_STEPS}"
        )));
    }
    let tolerance_m = match params.get("tolerance_m") {
        None | Some(Value::Null) => DragAim::DEFAULT.tolerance_m,
        Some(value) => match value.as_f64() {
            Some(t) if t.is_finite() && t >= 0.0 => t as f32,
            _ => return Err(bad("tolerance_m", "`tolerance_m` must be a number of 0 or more")),
        },
    };
    let opts = DragAim {
        dt: rate(params)?.dt(),
        max_ticks: max_ticks as u32,
        arc,
        tolerance_m,
    };
    let g = map_g(world.gravity_m_s2) * kind.gravity_scale;
    let angles = aim::launch_angles(delta, speed, g);
    let time = |pitch: f32| aim::time_of_flight(delta, speed, pitch, g);
    let solution = if drag {
        aim::solve_with_drag(&kind, &world, delta, speed, iterations as u8, &opts).map(|s| {
            json!({
                "pitch": s.pitch,
                "yaw": s.yaw,
                "velocity": s.velocity,
                "time_s": s.time_s,
                "miss_m": s.miss_m,
                "probes": s.probes,
            })
        })
    } else {
        None
    };
    Ok(json!({
        "reachable": angles.is_some(),
        "low": angles.map(|a| a.0),
        "high": angles.map(|a| a.1),
        "time_low": angles.and_then(|a| time(a.0)),
        "time_high": angles.and_then(|a| time(a.1)),
        "yaw": aim::yaw_to(delta),
        "gravity": g,
        "solution": solution,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(error: &RpcError) -> Option<&str> {
        error.data.as_ref().and_then(|d| d["code"].as_str())
    }

    #[test]
    fn simulate_answers_the_same_path_and_a_ground_impact() {
        let call = json!({
            "params": { "radius_m": 0.05, "restitution": 0.5, "max_bounces": 2 },
            "world": { "gravity_m_s2": 9.81, "air_density_kg_m3": 1.2 },
            "launch": { "pos": [0.0, 1.0, 0.0], "vel": [20.0, 15.0, 0.0] },
            "geometry": { "ground_y": 0.0 },
            "steps": 2000,
            "sample_every": 10
        });
        let a = projectile_simulate(&call).expect("flies");
        let b = projectile_simulate(&call).expect("flies");
        assert_eq!(a, b);
        assert_eq!(a["impact"]["reason"], "hit");
        assert_eq!(a["impact"]["target"], "world");
        assert_eq!(a["alive"], false);
        assert!(a["samples"].as_array().is_some_and(|s| s.len() > 5));
    }

    #[test]
    fn bad_params_and_steps_limit_have_their_codes() {
        let launch = json!({ "vel": [1.0, 1.0, 0.0] });
        for (call, field) in [
            (
                json!({ "launch": launch, "params": { "restitution": 2.0 } }),
                "restitution",
            ),
            (json!({ "launch": launch, "params": { "fuse_s": 0.0 } }), "fuse_s"),
            (
                json!({ "launch": launch, "world": { "gravity_m_s2": -1.0 } }),
                "world.gravity_m_s2",
            ),
            (json!({ "launch": { "vel": [1.0, 2.0] } }), "launch.vel"),
            (json!({}), "launch"),
        ] {
            let error = projectile_simulate(&call).expect_err("refused");
            assert_eq!(code(&error), Some("bad_params"), "{call}");
            assert_eq!(error.data.as_ref().and_then(|d| d["field"].as_str()), Some(field));
        }
        for call in [
            json!({ "launch": launch, "steps": 0 }),
            json!({ "launch": launch, "steps": 36_001 }),
            json!({ "launch": launch, "steps": 36_000 }),
        ] {
            let error = projectile_simulate(&call).expect_err("refused");
            assert_eq!(code(&error), Some("steps_limit"), "{call}");
        }
        let error = aim_solve(&json!({ "delta": [10.0, 0.0, 0.0], "speed": 30.0, "iterations": 33 }))
            .expect_err("refused");
        assert_eq!(code(&error), Some("steps_limit"));
        let error = aim_solve(&json!({ "delta": [10.0, 0.0, 0.0], "speed": 0.0 })).expect_err("refused");
        assert_eq!(code(&error), Some("bad_params"));
        // A wrong JSON type for an optional field is refused, never read as its default (ADR-2622).
        for (field, value) in [
            ("arc", json!(1)),
            ("arc", json!(true)),
            ("tolerance_m", json!("0.1")),
            ("tolerance_m", json!(false)),
            ("speed", json!("30")),
        ] {
            let mut call = json!({ "delta": [10.0, 0.0, 0.0], "speed": 30.0 });
            call[field] = value;
            let error = aim_solve(&call).expect_err("refused");
            assert_eq!(code(&error), Some("bad_params"), "{call}");
            let named = error.data.as_ref().and_then(|d| d["field"].as_str());
            assert_eq!(named, Some(field), "{call}");
        }
        for call in [
            json!({ "delta": [10.0, 0.0, 0.0], "speed": 30.0, "arc": null, "tolerance_m": null }),
            json!({ "delta": [10.0, 0.0, 0.0], "speed": 30.0, "arc": "high", "tolerance_m": 0.5 }),
        ] {
            aim_solve(&call).expect("a null or well-typed optional field is read");
        }
        let call = json!({ "delta": [10.0, 0.0, 0.0], "speed": 30.0, "world": { "low_g": 1 } });
        let error = aim_solve(&call).expect_err("a wrong-typed world.low_g is refused");
        assert_eq!(code(&error), Some("bad_params"));
        let named = error.data.as_ref().and_then(|d| d["field"].as_str());
        assert_eq!(named, Some("world.low_g"));
    }

    #[test]
    fn aim_solve_answers_both_arcs_and_a_drag_solution() {
        let answer = aim_solve(&json!({
            "delta": [150.0, 5.0, 40.0],
            "speed": 80.0,
            "params": { "drag_per_m": 0.004 },
            "drag": true,
            "iterations": 8
        }))
        .expect("solves");
        assert_eq!(answer["reachable"], true);
        let low = answer["low"].as_f64().expect("low");
        let high = answer["high"].as_f64().expect("high");
        assert!(low < high);
        let pitch = answer["solution"]["pitch"].as_f64().expect("a drag solution");
        assert!(pitch > low, "drag needs more pitch on the low arc");
        let far = aim_solve(&json!({ "delta": [5000.0, 0.0, 0.0], "speed": 80.0 })).expect("answers");
        assert_eq!(far["reachable"], false);
        assert_eq!(far["low"], Value::Null);
    }

    #[test]
    fn penetrate_answers_a_penetration_and_a_ricochet_with_their_codes() {
        let straight = json!({ "gravity_scale": 0.0, "drag_per_m": 0.0 });
        let rules = json!({
            "penetration_m": 0.02, "ref_speed_m_s": 300.0, "ricochet_angle_deg": 20.0,
            "ricochet_restitution": 0.5, "ricochet_friction": 0.1, "max_ricochets": 2
        });
        let sheet = json!({
            "params": straight, "rules": rules,
            "launch": { "pos": [0.0, 0.0, 0.0], "vel": [300.0, 0.0, 0.0] },
            "geometry": { "boxes": [
                { "min": [10.0, -5.0, -5.0], "max": [10.01, 5.0, 5.0], "armor": { "thickness_m": 0.01 } },
                { "min": [30.0, -5.0, -5.0], "max": [31.0, 5.0, 5.0] }
            ] },
            "steps": 60
        });
        let a = projectile_penetrate(&sheet).expect("flies");
        assert_eq!(a, projectile_penetrate(&sheet).expect("flies"));
        assert_eq!(a["events"][0]["kind"], "penetration");
        assert_eq!(a["impact"]["reason"], "hit");
        assert!(
            a["impact"]["point"][0]
                .as_f64()
                .is_some_and(|x| (x - 30.0).abs() < 1e-3)
        );
        // The same call through projectile_simulate stops at the sheet (armor is ignored there).
        let plain = projectile_simulate(&sheet).expect("flies");
        assert!(
            plain["impact"]["point"][0]
                .as_f64()
                .is_some_and(|x| (x - 10.0).abs() < 1e-3)
        );

        let (s, c) = (10.0_f64.to_radians().sin(), 10.0_f64.to_radians().cos());
        let slant = json!({
            "params": straight, "rules": rules,
            "launch": { "pos": [-50.0, 5.0, 0.0], "vel": [200.0, 0.0, 0.0] },
            "geometry": { "planes": [ { "normal": [-s, c, 0.0], "offset": 0.0 } ] },
            "steps": 60
        });
        let b = projectile_penetrate(&slant).expect("flies");
        assert_eq!(b["events"][0]["kind"], "ricochet");
        assert_eq!(b["impact"], Value::Null);

        for (call, field) in [
            (
                json!({ "launch": { "vel": [1.0, 0.0, 0.0] }, "rules": { "ricochet_angle_deg": 90.0 } }),
                "rules.ricochet_angle_deg",
            ),
            (
                json!({ "launch": { "vel": [1.0, 0.0, 0.0] }, "rules": { "ref_speed_m_s": 0.0 } }),
                "rules.ref_speed_m_s",
            ),
            (
                json!({ "launch": { "vel": [1.0, 0.0, 0.0] }, "geometry": { "boxes": [
                    { "min": [0.0, 0.0, 0.0], "max": [1.0, 1.0, 1.0], "armor": { "thickness_m": 0.0 } }
                ] } }),
                "geometry.boxes.armor.thickness_m",
            ),
            (
                json!({ "launch": { "vel": [1.0, 0.0, 0.0] }, "geometry": { "boxes": [
                    { "min": [0.0, 0.0, 0.0], "max": [1.0, 1.0, 1.0], "armor": { "thickness_m": 0.1, "ricochet": 1 } }
                ] } }),
                "geometry.boxes.armor.ricochet",
            ),
        ] {
            let error = projectile_penetrate(&call).expect_err("refused");
            assert_eq!(code(&error), Some("bad_params"), "{call}");
            assert_eq!(error.data.as_ref().and_then(|d| d["field"].as_str()), Some(field));
        }
        let error = projectile_penetrate(&json!({ "launch": { "vel": [1.0, 0.0, 0.0] }, "steps": 0 }))
            .expect_err("refused");
        assert_eq!(code(&error), Some("steps_limit"));
    }

    /// A half-space plate is met again at `t = 0` on every later tick (the module docs). Each
    /// event tick is sampled, and the book and the schema cap the answer at `MAX_SAMPLES`
    /// (`steps_limit` when the samples would pass it). The pre-check only counts
    /// `steps / sample_every`, so this call is allowed and then answers one sample per tick.
    #[test]
    fn penetrate_sample_list_stays_within_the_documented_cap() {
        let steps = MAX_SAMPLES * 2;
        let every = 2;
        assert_eq!(
            steps / every,
            MAX_SAMPLES,
            "the grid pre-check must allow this call"
        );
        let call = json!({
            "params": { "gravity_scale": 0.0, "drag_per_m": 0.0, "radius_m": 0.05 },
            "rules": {
                "penetration_m": 100.0,
                "ref_speed_m_s": 1.0,
                "ricochet_angle_deg": 0.0
            },
            "launch": { "pos": [-1.0, 0.0, 0.0], "vel": [100.0, 0.0, 0.0] },
            "geometry": {
                "planes": [{
                    "normal": [-1.0, 0.0, 0.0],
                    "offset": 0.0,
                    "armor": { "thickness_m": 0.001, "ricochet": false }
                }]
            },
            "steps": steps,
            "sample_every": every
        });
        match projectile_penetrate(&call) {
            Err(error) => assert_eq!(
                code(&error),
                Some("steps_limit"),
                "a call inside the grid budget must run or return steps_limit, got {error:?}"
            ),
            Ok(answer) => {
                let samples = answer["samples"].as_array().map(Vec::len).unwrap_or(0);
                let events = answer["events"].as_array().map(Vec::len).unwrap_or(0);
                assert!(
                    events > MAX_SAMPLES as usize,
                    "the fixture must re-penetrate past the cap so a short flight cannot pass it; events {events}"
                );
                assert!(
                    samples <= MAX_SAMPLES as usize,
                    "answered {samples} samples from {events} event ticks; the cap is {MAX_SAMPLES}"
                );
            }
        }
    }

    #[test]
    fn penetrate_sparse_flights_allow_the_cap_and_count_the_final_tick() {
        let mut call = json!({
            "params": { "gravity_scale": 0.0, "drag_per_m": 0.0 },
            "launch": { "vel": [1.0, 0.0, 0.0] },
            "steps": MAX_SAMPLES * 2,
            "sample_every": 2
        });
        let answer = projectile_penetrate(&call).expect("long sparse flight fits the sample budget");
        assert_eq!(answer["ticks"], MAX_SAMPLES * 2);
        assert_eq!(
            answer["samples"].as_array().expect("samples").len(),
            MAX_SAMPLES as usize
        );
        assert_eq!(answer["events"], json!([]));

        // The final tick is sampled even when it is between grid ticks.
        call["steps"] = json!(MAX_SAMPLES * 2 + 1);
        let error = projectile_penetrate(&call).expect_err("final tick would exceed the cap");
        assert_eq!(code(&error), Some("steps_limit"));
        assert!(
            error.data.as_ref().expect("data")["hint"]
                .as_str()
                .expect("hint")
                .contains("book/agents/det-penetration-hull-contact.md")
        );
    }

    /// Validation and `steps_limit` hints must name the page that documents this method.
    /// `book/agents/det-projectiles.md` does not.
    #[test]
    fn penetrate_errors_name_the_page_that_documents_the_method() {
        const PAGE: &str = "book/agents/det-penetration-hull-contact.md";
        let rules = projectile_penetrate(&json!({
            "launch": { "vel": [1.0, 0.0, 0.0] },
            "rules": { "ricochet_angle_deg": 90.0 }
        }))
        .expect_err("refused");
        let steps = projectile_penetrate(&json!({
            "launch": { "vel": [1.0, 0.0, 0.0] },
            "steps": 0
        }))
        .expect_err("refused");
        for error in [&rules, &steps] {
            let hint = error.data.as_ref().and_then(|d| d["hint"].as_str()).unwrap_or("");
            assert!(
                hint.contains(PAGE),
                "hint must name the method's book page, got {hint}"
            );
        }
    }

    #[test]
    fn projectile_simulate_supports_bounce_contact_modes() {
        let base_call = |mode: Option<&str>| {
            let mut params = json!({
                "gravity_scale": 0.0,
                "drag_per_m": 0.0,
                "restitution": 0.8,
                "friction": 0.0,
                "max_bounces": 4
            });
            if let Some(m) = mode {
                params["contact"] = json!(m);
            }
            projectile_simulate(&json!({
                "rate_hz": 10,
                "launch": { "pos": [0.0, 0.5, 0.0], "vel": [10.0, -20.0, 0.0] },
                "params": params,
                "geometry": { "ground_y": 0.0 },
                "steps": 1,
                "sample_every": 1
            }))
            .expect("simulate")
        };
        let default_res = base_call(None);
        let stop_res = base_call(Some("stop_at_contact"));
        let snap_res = base_call(Some("snap_at_tick_end"));
        let carry_res = base_call(Some("carry_remainder"));
        assert_eq!(default_res, stop_res);
        assert_eq!(stop_res["samples"][0]["pos"], json!([0.25_f32, 0.0_f32, 0.0_f32]));
        assert_eq!(snap_res["samples"][0]["pos"], json!([1.0_f32, 0.0_f32, 0.0_f32]));
        assert_eq!(carry_res["samples"][0]["pos"], json!([1.0_f32, 1.2_f32, 0.0_f32]));
    }
}
