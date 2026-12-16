// SPDX-License-Identifier: MPL-2.0
//! Agent surface for framework hover contacts (ADR-15613, `book/agents/det-hover-contacts.md`).
//!
//! `detsim.hover_contact_inspect` reads the running [`DetHoverContacts`] resource when `hulls` is
//! absent, or steps a stateless scene when `hulls` is present. `detsim.hover_contact_step` and
//! `detsim.hover_contact_assert` always step a stateless scene. The scene uses the same
//! [`simulate_hover_contacts`] path as [`DetHoverPlugin`].
//!
//! Error codes: `hover_bad_params` (`data.field`, `data.reason`), `hover_bad_input`,
//! `hover_steps_limit` (`steps` outside 1..=10000), `hover_contact_assert` (an `expect` check failed;
//! `data.reason` and `data.events`).

use regia_detsim::hover::host::{FlatFloor, HoverBody};
use regia_detsim::tick::tick_dt;
use regia_ecs::prelude::World;
use regia_framework::det_hover::{
    ContactParticipant, ContactSim, ContactSimRequest, DetHoverContact, DetHoverContacts, DetHoverObstacle,
    simulate_hover_contacts,
};
use serde_json::{Map, Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

use super::{bad_input, f32_of, hull_from, object};

const PAGE: &str = "see book/agents/det-hover-contacts.md";
const MAX_HULLS: usize = 32;
const MAX_OBSTACLES: usize = 64;
const MAX_STEPS: u64 = 10_000;
const MAX_LISTED_EVENTS: usize = 256;

fn bad_params(field: &str, reason: &str, message: impl Into<String>) -> RpcError {
    let mut err = RpcError::new(
        INVALID_PARAMS,
        "hover_bad_params",
        format!("[hover_bad_params] {}", message.into()),
        format!("send hulls, obstacles, steps, dt, floor_y and mode as documented; {PAGE}"),
    );
    if let Some(Value::Object(data)) = err.data.as_mut() {
        data.insert("field".into(), Value::String(field.into()));
        data.insert("reason".into(), Value::String(reason.into()));
    }
    err
}

fn steps_limit(value: &Value) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "hover_steps_limit",
        format!("[hover_steps_limit] `steps` = {value} is not a whole number from 1 to {MAX_STEPS}"),
        format!("split a longer run into calls; {PAGE}"),
    )
}

fn assert_failed(reason: &str, sim: &ContactSim) -> RpcError {
    let mut err = RpcError::new(
        INVALID_PARAMS,
        "hover_contact_assert",
        format!("[hover_contact_assert] {reason}"),
        format!("loosen expect or change the scene; {PAGE}"),
    );
    if let Some(Value::Object(data)) = err.data.as_mut() {
        data.insert("reason".into(), Value::String(reason.into()));
        data.insert("event_count".into(), json!(sim.events.len()));
        data.insert(
            "events".into(),
            Value::Array(
                sim.events
                    .iter()
                    .take(MAX_LISTED_EVENTS)
                    .map(event_json)
                    .collect(),
            ),
        );
    }
    err
}

fn array<'a>(params: &'a Value, key: &str, max: usize) -> Result<Option<&'a Vec<Value>>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) if items.len() <= max => Ok(Some(items)),
        Some(Value::Array(_)) => Err(bad_params(
            key,
            "too_many",
            format!("`{key}` holds more than {max} entries"),
        )),
        Some(_) => Err(bad_params(key, "wrong_type", format!("`{key}` must be an array"))),
    }
}

fn steps_of(params: &Value, default_steps: u64) -> Result<u64, RpcError> {
    match params.get("steps").filter(|v| !v.is_null()) {
        None => Ok(default_steps),
        Some(v) => match v.as_u64() {
            Some(n) if (1..=MAX_STEPS).contains(&n) => Ok(n),
            _ => Err(steps_limit(v)),
        },
    }
}

fn dt_of(params: &Value) -> Result<f32, RpcError> {
    match params.get("dt").filter(|v| !v.is_null()) {
        None => Ok(tick_dt()),
        Some(v) => {
            let dt = f32_of(v, "dt")?;
            if dt > 0.0 && dt <= 0.1 {
                Ok(dt)
            } else {
                Err(bad_input(format!("`dt` = {dt} must be in (0, 0.1]")))
            }
        }
    }
}

fn floor_y_of(params: &Value) -> Result<f32, RpcError> {
    match params.get("floor_y").filter(|v| !v.is_null()) {
        None => Ok(0.0),
        Some(v) => f32_of(v, "floor_y"),
    }
}

fn fast_of(params: &Value) -> Result<bool, RpcError> {
    match params.get("mode").filter(|v| !v.is_null()) {
        None => Ok(false),
        Some(Value::String(mode)) if mode == "strict" => Ok(false),
        Some(Value::String(mode)) if mode == "fast" => Ok(true),
        Some(Value::String(mode)) => Err(bad_params(
            "mode",
            "out_of_range",
            format!("`mode` {mode:?} is not strict or fast"),
        )),
        Some(_) => Err(bad_params("mode", "wrong_type", "`mode` must be a string")),
    }
}

fn pos_of(item: &Map<String, Value>, floor_y: f32) -> Result<[f32; 3], RpcError> {
    let Some(value) = item.get("pos").filter(|v| !v.is_null()) else {
        return Err(bad_input("`pos` is required on each hull"));
    };
    let Some(arr) = value.as_array() else {
        return Err(bad_input("`pos` must be [x, z] or [x, y, z]"));
    };
    match arr.as_slice() {
        [x, z] => Ok([f32_of(x, "pos.x")?, floor_y, f32_of(z, "pos.z")?]),
        [x, y, z] => Ok([f32_of(x, "pos.x")?, f32_of(y, "pos.y")?, f32_of(z, "pos.z")?]),
        _ => Err(bad_input("`pos` must be [x, z] or [x, y, z]")),
    }
}

fn axes_of(item: &Map<String, Value>) -> Result<[f32; 3], RpcError> {
    match item.get("input").filter(|v| !v.is_null()) {
        None => Ok([0.0; 3]),
        Some(Value::Array(axes)) if axes.len() == 3 => Ok([
            f32_of(&axes[0], "input[0]")?,
            f32_of(&axes[1], "input[1]")?,
            f32_of(&axes[2], "input[2]")?,
        ]),
        Some(_) => Err(bad_input("`input` must be [throttle, strafe, steer]")),
    }
}

fn flag(item: &Map<String, Value>, key: &str) -> Result<bool, RpcError> {
    match item.get(key).filter(|v| !v.is_null()) {
        None => Ok(false),
        Some(Value::Bool(v)) => Ok(*v),
        Some(_) => Err(bad_input(format!("`{key}` must be a boolean"))),
    }
}

fn parse_hulls(items: &[Value], floor_y: f32) -> Result<Vec<ContactParticipant>, RpcError> {
    let mut parts = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let Some(map) = item.as_object() else {
            return Err(bad_params(
                "hulls",
                "wrong_type",
                format!("hulls[{index}] must be an object"),
            ));
        };
        let hull = hull_from(item)?;
        let half_height = match map.get("half_height_m").filter(|v| !v.is_null()) {
            None => 0.75,
            Some(v) => f32_of(v, "half_height_m")?,
        };
        let mass_kg = match map.get("mass_kg").filter(|v| !v.is_null()) {
            None => 1000.0,
            Some(v) => f32_of(v, "mass_kg")?,
        };
        let shape = DetHoverContact::footprint(&hull, half_height, mass_kg);
        if let Err(error) = shape.shape().validate() {
            return Err(bad_params("hulls", error.code(), error.to_string()));
        }
        let pos = pos_of(map, floor_y)?;
        let yaw = match map.get("yaw").filter(|v| !v.is_null()) {
            None => 0.0,
            Some(v) => f32_of(v, "yaw")?,
        };
        let mut body = HoverBody::at_rest(pos, yaw, &hull.params);
        if let Some(value) = map.get("velocity").filter(|v| !v.is_null()) {
            let Some(axes) = value.as_array() else {
                return Err(bad_input("`velocity` must be [vx, vy, vz]"));
            };
            if axes.len() != 3 {
                return Err(bad_input("`velocity` must be [vx, vy, vz]"));
            }
            let vx = f32_of(&axes[0], "velocity[0]")?;
            let vy = f32_of(&axes[1], "velocity[1]")?;
            let vz = f32_of(&axes[2], "velocity[2]")?;
            body.state.velocity = [vx, vy, vz];
            body.state.vertical_vel = vy;
        }
        let axes = axes_of(map)?;
        let id = match map.get("id").filter(|v| !v.is_null()) {
            None => index as u64,
            Some(v) => v
                .as_u64()
                .ok_or_else(|| bad_input("`id` must be a whole number"))?,
        };
        parts.push(ContactParticipant {
            id,
            tie: index as u64,
            hull,
            shape: shape.shape().clone(),
            body,
            input: super::DetHoverInput {
                throttle: axes[0],
                strafe: axes[1],
                steer: axes[2],
                hop: flag(map, "hop")?,
                jump: flag(map, "jump")?,
            },
        });
    }
    Ok(parts)
}

fn parse_obstacles(items: &[Value]) -> Result<Vec<DetHoverObstacle>, RpcError> {
    let mut obstacles = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let Some(map) = item.as_object() else {
            return Err(bad_params(
                "obstacles",
                "wrong_type",
                format!("obstacles[{index}] must be an object"),
            ));
        };
        let id = match map.get("id").filter(|v| !v.is_null()) {
            None => u32::try_from(index).unwrap_or(u32::MAX),
            Some(v) => v
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| bad_input("`id` must be a whole number that fits in u32"))?,
        };
        let centre = vec3_of(map, "centre")?;
        let half = vec3_of(map, "half")?;
        obstacles.push(DetHoverObstacle { id, centre, half });
    }
    Ok(obstacles)
}

fn vec3_of(map: &Map<String, Value>, key: &str) -> Result<[f32; 3], RpcError> {
    let Some(value) = map.get(key).filter(|v| !v.is_null()) else {
        return Err(bad_input(format!("`{key}` is required")));
    };
    let Some(arr) = value.as_array() else {
        return Err(bad_input(format!("`{key}` must be [x, y, z]")));
    };
    if arr.len() != 3 {
        return Err(bad_input(format!("`{key}` must be [x, y, z]")));
    }
    Ok([
        f32_of(&arr[0], &format!("{key}[0]"))?,
        f32_of(&arr[1], &format!("{key}[1]"))?,
        f32_of(&arr[2], &format!("{key}[2]"))?,
    ])
}

struct Scene {
    parts: Vec<ContactParticipant>,
    obstacles: Vec<DetHoverObstacle>,
    steps: u32,
    dt: f32,
    floor_y: f32,
    fast: bool,
}

fn parse_scene(params: &Value, hulls_required: bool, default_steps: u64) -> Result<Scene, RpcError> {
    let steps = u32::try_from(steps_of(params, default_steps)?).unwrap_or(u32::MAX);
    let dt = dt_of(params)?;
    let floor_y = floor_y_of(params)?;
    let fast = fast_of(params)?;
    let hull_items = match array(params, "hulls", MAX_HULLS)? {
        None if hulls_required => {
            return Err(bad_params("hulls", "missing", "`hulls` is required"));
        }
        Some(items) if hulls_required && items.is_empty() => {
            return Err(bad_params("hulls", "missing", "`hulls` needs at least one hull"));
        }
        None => Some([].as_slice()),
        Some(items) => Some(items.as_slice()),
    };
    let Some(hull_items) = hull_items else {
        return Err(bad_params("hulls", "missing", "`hulls` is required"));
    };
    let obstacle_items = array(params, "obstacles", MAX_OBSTACLES)?
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    Ok(Scene {
        parts: parse_hulls(hull_items, floor_y)?,
        obstacles: parse_obstacles(obstacle_items)?,
        steps,
        dt,
        floor_y,
        fast,
    })
}

fn run_scene(scene: &Scene) -> Result<ContactSim, RpcError> {
    let mut parts = scene.parts.clone();
    let world = super::world_from(&Value::Null)?;
    let request = ContactSimRequest {
        obstacles: &scene.obstacles,
        world: &world,
        dt: scene.dt,
        steps: scene.steps,
        fast: scene.fast,
    };
    simulate_hover_contacts(&mut parts, &FlatFloor(scene.floor_y), &request)
        .map_err(|error| bad_params("hulls", error.code(), error.to_string()))
}

fn kind_name(kind: regia_detsim::hover::host::HoverContactKind) -> &'static str {
    use regia_detsim::hover::host::HoverContactKind;
    match kind {
        HoverContactKind::Obstacle => "obstacle",
        HoverContactKind::Push => "push",
        HoverContactKind::Controller => "controller",
    }
}

fn event_json(event: &regia_detsim::hover::host::HoverContactEvent) -> Value {
    json!({
        "kind": kind_name(event.kind),
        "a": event.a,
        "b": event.b,
        "normal_impulse": event.normal_impulse,
        "closing_speed": event.closing_speed,
        "point": event.point,
        "normal": event.normal,
    })
}

fn scene_value(scene: &Scene, sim: &ContactSim, ok_flag: Option<bool>) -> Value {
    let events: Vec<Value> = sim
        .events
        .iter()
        .take(MAX_LISTED_EVENTS)
        .map(event_json)
        .collect();
    let hulls: Vec<Value> = sim
        .bodies
        .iter()
        .enumerate()
        .map(|(index, body)| {
            json!({
                "index": index,
                "id": scene.parts.get(index).map(|p| p.id).unwrap_or(index as u64),
                "pos": body.pos,
                "yaw": body.state.yaw,
                "velocity": body.state.velocity,
            })
        })
        .collect();
    let mut value = json!({
        "source": "scene",
        "steps": scene.steps,
        "dt": scene.dt,
        "floor_y": scene.floor_y,
        "mode": if scene.fast { "fast" } else { "strict" },
        "state_hash": format!("{:016x}", sim.state_hash),
        "contacts_applied": sim.contacts_applied,
        "hops": sim.hops,
        "jumps": sim.jumps,
        "recovered": sim.recovered,
        "skipped_obstacles": sim.skipped_obstacles,
        "event_count": sim.events.len(),
        "events": events,
        "hulls": hulls,
        "error": Value::Null,
    });
    if let Some(ok_flag) = ok_flag
        && let Some(map) = value.as_object_mut()
    {
        map.insert("ok".into(), json!(ok_flag));
    }
    value
}

fn live_value(world: &World) -> Value {
    let Some(contacts) = world.get_resource::<DetHoverContacts>() else {
        return json!({
            "source": "world",
            "events": [],
            "event_count": 0,
            "contacts_applied": 0,
            "hulls": 0,
            "state_hash": "0000000000000000",
            "error": Value::Null,
            "skipped_obstacles": 0,
        });
    };
    let events: Vec<Value> = contacts
        .events()
        .iter()
        .take(MAX_LISTED_EVENTS)
        .map(event_json)
        .collect();
    json!({
        "source": "world",
        "events": events,
        "event_count": contacts.events().len(),
        "contacts_applied": contacts.contacts_applied(),
        "hulls": contacts.contact_hulls(),
        "state_hash": format!("{:016x}", contacts.state_hash()),
        "error": contacts.error(),
        "skipped_obstacles": contacts.skipped_obstacles(),
    })
}

/// `detsim.hover_contact_inspect`: read the live contact resource, or step a stateless scene.
pub(crate) fn hover_contact_inspect(world: &World, params: &Value) -> Result<Value, RpcError> {
    // Out-of-range `steps` fails even when the call only reads the world.
    let _steps = steps_of(params, 1)?;
    match array(params, "hulls", MAX_HULLS)? {
        None => {
            // The scene fields are unused on the live read, but a wrong-typed one is still
            // refused so a caller never mistakes it for an accepted value.
            dt_of(params)?;
            floor_y_of(params)?;
            fast_of(params)?;
            array(params, "obstacles", MAX_OBSTACLES)?;
            Ok(live_value(world))
        }
        Some(_) => {
            let scene = parse_scene(params, true, 1)?;
            let sim = run_scene(&scene)?;
            Ok(scene_value(&scene, &sim, None))
        }
    }
}

/// `detsim.hover_contact_step`: step a stateless contact scene.
pub(crate) fn hover_contact_step(params: &Value) -> Result<Value, RpcError> {
    let scene = parse_scene(params, true, 1)?;
    let sim = run_scene(&scene)?;
    Ok(scene_value(&scene, &sim, None))
}

/// `detsim.hover_contact_assert`: step a scene and check `expect`.
pub(crate) fn hover_contact_assert(params: &Value) -> Result<Value, RpcError> {
    let scene = parse_scene(params, true, 1)?;
    let Some(expect) = object(params, "expect")? else {
        return Err(bad_params("expect", "missing", "`expect` is required"));
    };
    let sim = run_scene(&scene)?;
    check_expect(expect, &sim)?;
    Ok(scene_value(&scene, &sim, Some(true)))
}

fn check_expect(expect: &Map<String, Value>, sim: &ContactSim) -> Result<(), RpcError> {
    if expect.is_empty() {
        return Err(bad_params(
            "expect",
            "empty",
            "`expect` needs min_events, max_events, kinds, hull_z_below, hull_z_above or separated",
        ));
    }
    let count = sim.events.len() as u64;
    if let Some(v) = expect.get("min_events").filter(|v| !v.is_null()) {
        let min = v
            .as_u64()
            .ok_or_else(|| bad_params("expect", "wrong_type", "`min_events` must be a whole number"))?;
        if count < min {
            return Err(assert_failed(
                &format!("event_count {count} is below min_events {min}"),
                sim,
            ));
        }
    }
    if let Some(v) = expect.get("max_events").filter(|v| !v.is_null()) {
        let max = v
            .as_u64()
            .ok_or_else(|| bad_params("expect", "wrong_type", "`max_events` must be a whole number"))?;
        if count > max {
            return Err(assert_failed(
                &format!("event_count {count} is above max_events {max}"),
                sim,
            ));
        }
    }
    if let Some(v) = expect.get("kinds").filter(|v| !v.is_null()) {
        let Some(kinds) = v.as_array() else {
            return Err(bad_params(
                "expect",
                "wrong_type",
                "`kinds` must be an array of strings",
            ));
        };
        for kind in kinds {
            let Some(name) = kind.as_str() else {
                return Err(bad_params(
                    "expect",
                    "wrong_type",
                    "`kinds` entries must be strings",
                ));
            };
            if !matches!(name, "obstacle" | "push" | "controller") {
                return Err(bad_params(
                    "expect",
                    "out_of_range",
                    format!("`kinds` entry {name:?} is not obstacle, push or controller"),
                ));
            }
            let present = sim.events.iter().any(|event| kind_name(event.kind) == name);
            if !present {
                return Err(assert_failed(&format!("no event of kind {name}"), sim));
            }
        }
    }
    if let Some(v) = expect.get("hull_z_below").filter(|v| !v.is_null()) {
        let (index, z) = expect_z(v, "hull_z_below")?;
        let actual = hull_z(sim, index)?;
        if actual.partial_cmp(&z) != Some(std::cmp::Ordering::Less) {
            return Err(assert_failed(
                &format!("hull {index} z {actual} is not below {z}"),
                sim,
            ));
        }
    }
    if let Some(v) = expect.get("hull_z_above").filter(|v| !v.is_null()) {
        let (index, z) = expect_z(v, "hull_z_above")?;
        let actual = hull_z(sim, index)?;
        if actual.partial_cmp(&z) != Some(std::cmp::Ordering::Greater) {
            return Err(assert_failed(
                &format!("hull {index} z {actual} is not above {z}"),
                sim,
            ));
        }
    }
    if let Some(v) = expect.get("separated").filter(|v| !v.is_null()) {
        let Some(map) = v.as_object() else {
            return Err(bad_params(
                "expect",
                "wrong_type",
                "`separated` must be an object { a, b, min_dz }",
            ));
        };
        let a = index_of(map, "a")?;
        let b = index_of(map, "b")?;
        let min_dz = match map.get("min_dz").filter(|v| !v.is_null()) {
            Some(v) => f32_of(v, "min_dz")?,
            None => return Err(bad_params("expect", "missing", "`separated.min_dz` is required")),
        };
        let za = hull_z(sim, a)?;
        let zb = hull_z(sim, b)?;
        let gap = zb - za;
        if gap.partial_cmp(&min_dz).is_none_or(std::cmp::Ordering::is_lt) {
            return Err(assert_failed(
                &format!("hull {b} z minus hull {a} z is {gap} which is below min_dz {min_dz}"),
                sim,
            ));
        }
    }
    Ok(())
}

fn expect_z(value: &Value, name: &str) -> Result<(usize, f32), RpcError> {
    let Some(map) = value.as_object() else {
        return Err(bad_params(
            "expect",
            "wrong_type",
            format!("`{name}` must be an object {{ index, z }}"),
        ));
    };
    let index = index_of(map, "index")?;
    let Some(z) = map.get("z").filter(|v| !v.is_null()) else {
        return Err(bad_params("expect", "missing", format!("`{name}.z` is required")));
    };
    Ok((index, f32_of(z, "z")?))
}

fn index_of(map: &Map<String, Value>, key: &str) -> Result<usize, RpcError> {
    let Some(v) = map.get(key).filter(|v| !v.is_null()) else {
        return Err(bad_params("expect", "missing", format!("`{key}` is required")));
    };
    v.as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| bad_params("expect", "wrong_type", format!("`{key}` must be a whole number")))
}

fn hull_z(sim: &ContactSim, index: usize) -> Result<f32, RpcError> {
    sim.bodies.get(index).map(|body| body.pos[2]).ok_or_else(|| {
        bad_params(
            "expect",
            "out_of_range",
            format!("hull index {index} is outside the scene"),
        )
    })
}

#[cfg(test)]
mod tests {
    use regia_app::prelude::*;
    use serde_json::json;

    use super::*;
    use crate::dispatch::{AgentInbox, process_requests};
    use crate::protocol::{Request, Response};
    use crate::safety::{AgentConfig, AgentPermissions};
    use crate::server::Inbound;

    fn call(world: &mut World, method: &str, params: Value) -> Response {
        let (inbox_tx, inbox_rx) = crossbeam_channel::unbounded();
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        inbox_tx
            .send(Inbound {
                request: Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(1)),
                    method: method.into(),
                    params,
                },
                reply: reply_tx,
            })
            .expect("queue request");
        world.insert_resource(AgentInbox(inbox_rx));
        process_requests(world);
        reply_rx.try_recv().expect("dispatcher answered")
    }

    fn ok_call(world: &mut World, method: &str, params: Value) -> Value {
        let response = call(world, method, params);
        assert!(response.error.is_none(), "{method}: {:?}", response.error);
        response.result.expect("a result")
    }

    fn code_of(world: &mut World, method: &str, params: Value) -> String {
        let response = call(world, method, params);
        let error = response
            .error
            .unwrap_or_else(|| panic!("{method} succeeded: {:?}", response.result));
        error
            .data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    fn bare_app() -> App {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins).insert_resource(AgentPermissions {
            config: AgentConfig {
                rate_limit_per_second: 10_000,
                heavy_rate_limit_per_second: 10_000,
                ..AgentConfig::default()
            },
            source: None,
        });
        app.init_resource::<crate::safety::AuditLog>();
        app.init_resource::<crate::safety::AgentSession>();
        app
    }

    #[test]
    fn detsim_hover_contact_inspect_reads_an_empty_world() {
        let mut app = bare_app();
        let value = ok_call(app.world_mut(), "detsim.hover_contact_inspect", json!({}));
        assert_eq!(value["source"], "world");
        assert_eq!(value["hulls"], 0);
        assert_eq!(value["event_count"], 0);
    }

    #[test]
    fn detsim_hover_contact_inspect_rejects_wrong_typed_scene_fields_on_live_read() {
        let mut app = bare_app();
        let world = app.world_mut();
        for (field, params) in [
            ("dt", json!({ "dt": "5" })),
            ("floor_y", json!({ "floor_y": "5" })),
            ("mode", json!({ "mode": 12345 })),
            ("obstacles", json!({ "obstacles": "not an array" })),
        ] {
            let response = call(world, "detsim.hover_contact_inspect", params);
            let error = response
                .error
                .unwrap_or_else(|| panic!("wrong-typed `{field}` was accepted: {:?}", response.result));
            assert_eq!(
                error.code,
                crate::protocol::INVALID_PARAMS,
                "field `{field}`: {error:?}"
            );
        }
    }

    #[test]
    fn detsim_hover_contact_step_and_assert_and_strict_matches_fast() {
        let mut app = bare_app();
        let world = app.world_mut();
        let step = ok_call(
            world,
            "detsim.hover_contact_step",
            json!({
                "hulls": [
                    { "pos": [0.0, 0.0], "input": [1.0, 0.0, 0.0] },
                    { "pos": [0.0, 3.0] }
                ],
                "steps": 60,
                "mode": "strict"
            }),
        );
        assert_eq!(step["source"], "scene");
        assert!(
            step["hulls"][1]["pos"][2].as_f64().unwrap_or(0.0)
                - step["hulls"][0]["pos"][2].as_f64().unwrap_or(0.0)
                >= 3.5
        );
        let fast = ok_call(
            world,
            "detsim.hover_contact_step",
            json!({
                "hulls": [
                    { "pos": [0.0, 0.0], "input": [1.0, 0.0, 0.0] },
                    { "pos": [0.0, 3.0] }
                ],
                "steps": 60,
                "mode": "fast"
            }),
        );
        assert_eq!(step["state_hash"], fast["state_hash"]);
        let asserted = ok_call(
            world,
            "detsim.hover_contact_assert",
            json!({
                "hulls": [
                    { "pos": [0.0, 0.0], "input": [1.0, 0.0, 0.0] },
                    { "pos": [0.0, 3.0] }
                ],
                "steps": 60,
                "expect": { "separated": { "a": 0, "b": 1, "min_dz": 3.5 }, "min_events": 1 }
            }),
        );
        assert_eq!(asserted["ok"], true);
        assert_eq!(
            code_of(
                world,
                "detsim.hover_contact_assert",
                json!({
                    "hulls": [{ "pos": [0.0, 0.0] }],
                    "steps": 1,
                    "expect": { "min_events": 1000 }
                }),
            ),
            "hover_contact_assert"
        );
        assert_eq!(
            code_of(
                world,
                "detsim.hover_contact_step",
                json!({ "hulls": [{ "pos": [0.0, 0.0] }], "steps": 0 })
            ),
            "hover_steps_limit"
        );
        assert_eq!(
            code_of(world, "detsim.hover_contact_inspect", json!({ "steps": 10001 })),
            "hover_steps_limit"
        );
    }

    #[test]
    fn detsim_hover_contact_step_stops_at_an_obstacle() {
        let mut app = bare_app();
        let value = ok_call(
            app.world_mut(),
            "detsim.hover_contact_step",
            json!({
                "hulls": [{ "pos": [0.0, 0.0], "input": [1.0, 0.0, 0.0] }],
                "obstacles": [{ "id": 1, "centre": [0.0, 1.0, 6.0], "half": [4.0, 2.0, 0.5] }],
                "steps": 180
            }),
        );
        let z = value["hulls"][0]["pos"][2].as_f64().unwrap_or(99.0);
        assert!(z < 5.0, "hull z={z}");
        assert!(value["event_count"].as_u64().unwrap_or(0) > 0);
    }
}
