// SPDX-License-Identifier: MPL-2.0
//! Navmesh player driver agent surface (spec 41 §§ 14.2 and 14.3, ADR-16452).
//!
//! `playtest.drive` plans a navmesh corridor from the player to the goal, resolves movement,
//! jump, and interact actions from the project's [`regia_input::InputConfig`], and injects
//! action-level input through [`crate::playtest::inject_input`] on every fixed step.
//! `playtest.drive_status` reports progress and `playtest.drive_cancel` stops the drive and
//! releases all held actions.

use std::path::PathBuf;

use crossbeam_channel::Sender;
use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_framework::camera::CameraRig;
use regia_framework::character::CharacterState;
use regia_framework::play_detect::{FindingSubject, PlayDetect};
use regia_framework::play_driver::{
    ActionCommand, ActionMapError, ActionOverrides, DEFAULT_TIMEOUT_FRAMES, DriveConfig, DriveOutcome,
    DriveStepInput, DriveSummary, DriverActionMap, PlayDriver,
};
use regia_framework::tags::{Tag, TagContainer};
use regia_nav::{NavMesh, NavObstacles, NavQuery, NavTileCache};
use regia_scene::{GlobalTransform, Transform, components::Name};
use serde_json::{Map, Value, json};

use crate::protocol::{self, Response, RpcError};
use crate::seeing::Outcome;

/// Maximum `timeout_frames` accepted by `playtest.drive`.
const MAX_TIMEOUT_FRAMES: u64 = 1_000_000;
/// Half-extents used to snap player/goal positions onto the navmesh (covers capsule centers
/// standing above the floor).
const NAV_QUERY_EXTENTS: Vec3 = Vec3::new(2.0, 4.0, 2.0);

#[derive(Debug, Clone)]
enum GoalSpec {
    Position(Vec3),
    Entity(Entity),
    Tag(String),
}

struct ActiveDrive {
    driver: PlayDriver,
    goal: GoalSpec,
    record_path: Option<PathBuf>,
    id: Value,
    reply: Sender<Response>,
}

/// Host state for an active `playtest.drive` session.
#[derive(Resource, Default)]
pub(crate) struct PlayDriverHost {
    active: Option<ActiveDrive>,
}

/// Installs the player driver resource, fixed-step steering system, and stage-change cleanup.
pub(crate) fn install(app: &mut App) {
    app.init_resource::<PlayDriverHost>()
        .add_systems(FixedUpdate, step_driver.before(regia_input::InputSet::Evaluation));
    app.world_mut()
        .get_resource_or_init::<regia_app::stage::StageCarry>()
        .custom("regia_agent::play_driver::active", |world| {
            let _ = drive_cancel(world);
            None
        });
}

/// `playtest.drive`: steers the player to `goal` along the navmesh through real input bindings.
pub(crate) fn drive(world: &mut World, params: &Value, id: Value, reply: Sender<Response>) -> Outcome {
    if world
        .get_resource::<PlayDriverHost>()
        .is_some_and(|host| host.active.is_some())
    {
        return Outcome::Done(Err(drive_busy()));
    }

    let (goal, section_name) = match parse_goal(params) {
        Ok(parsed) => parsed,
        Err(error) => return Outcome::Done(Err(error)),
    };
    let timeout_frames = match parse_timeout(params) {
        Ok(frames) => frames,
        Err(error) => return Outcome::Done(Err(error)),
    };
    let overrides = match parse_action_overrides(params) {
        Ok(overrides) => overrides,
        Err(error) => return Outcome::Done(Err(error)),
    };
    let then_raw = match parse_then(params) {
        Ok(then) => then,
        Err(error) => return Outcome::Done(Err(error)),
    };
    let record_path = match parse_record_path(world, params) {
        Ok(path) => path,
        Err(error) => return Outcome::Done(Err(error)),
    };

    if !has_navmesh(world) {
        return Outcome::Done(Err(drive_no_navmesh()));
    }

    if world.get_resource::<regia_input::InputInjection>().is_none()
        || world.get_resource::<regia_input::InputConfig>().is_none()
    {
        return Outcome::Done(Err(RpcError::new(
            protocol::UNSUPPORTED,
            "F0013",
            "no InputPlugin or InputInjection in this app",
            "add regia_input::InputPlugin to drive through bindings",
        )));
    }

    let action_map = {
        let config = world.resource::<regia_input::InputConfig>();
        match DriverActionMap::resolve(config, &overrides) {
            Ok(map) => map,
            Err(error) => return Outcome::Done(Err(action_map_error(error))),
        }
    };

    let then_action = match resolve_then_action(world, &action_map, then_raw.as_deref()) {
        Ok(resolved) => resolved,
        Err(error) => return Outcome::Done(Err(error)),
    };

    let Some(player) = find_player_entity(world) else {
        return Outcome::Done(Err(RpcError::not_found(
            "no player entity found in this world",
            "spawn a PlayerController or Character entity before calling playtest.drive",
        )));
    };
    let Some(start_pos) = entity_position(world, player) else {
        return Outcome::Done(Err(RpcError::not_found(
            "player entity has no Transform",
            "attach Transform to the player entity",
        )));
    };
    let goal_pos = match resolve_goal_position(world, &goal, start_pos) {
        Ok(pos) => pos,
        Err(error) => return Outcome::Done(Err(error)),
    };

    let initial_path = find_nav_path(world, start_pos, goal_pos);
    let step_ms = fixed_step_ms(world);
    let config = DriveConfig {
        timeout_frames,
        step_ms,
        section_name,
        record: record_path.is_some(),
        then_action,
        ..DriveConfig::default()
    };

    let driver = PlayDriver::start(config, action_map, start_pos, goal_pos, initial_path);
    if record_path.is_some()
        && let Some(mut detect) = world.get_resource_mut::<PlayDetect>()
    {
        detect.set_recording(Some(0));
    }

    if world.get_resource::<PlayDriverHost>().is_none() {
        world.insert_resource(PlayDriverHost::default());
    }
    world.resource_mut::<PlayDriverHost>().active = Some(ActiveDrive {
        driver,
        goal,
        record_path,
        id,
        reply,
    });
    Outcome::Deferred
}

/// `playtest.drive_status`: reports the active drive's progress, or idle state.
pub(crate) fn drive_status(world: &mut World) -> Result<Value, RpcError> {
    let Some(host) = world.get_resource::<PlayDriverHost>() else {
        return Ok(idle_status());
    };
    let Some(active) = &host.active else {
        return Ok(idle_status());
    };
    let status = active.driver.status();
    Ok(json!({
        "active": true,
        "frames": status.frames,
        "distance_m": status.distance_m,
        "replans": status.replans,
        "jumps": status.jumps,
        "position": v3(status.position),
        "goal": v3(status.goal_position),
        "remaining_m": status.remaining_m,
        "waypoints_left": status.waypoints_left,
        "recording": status.recording,
    }))
}

/// `playtest.drive_cancel`: stops an active drive and releases all held actions.
pub(crate) fn drive_cancel(world: &mut World) -> Result<Value, RpcError> {
    let active = world
        .get_resource_mut::<PlayDriverHost>()
        .and_then(|mut host| host.active.take());
    let Some(mut active) = active else {
        return Ok(json!({
            "cancelled": false,
            "frames": 0,
            "distance_m": 0.0,
        }));
    };
    let out = active.driver.cancel();
    let _ = inject_commands(world, &out.commands);
    let track_str = finalize_track(world, &mut active.driver, active.record_path.as_ref());
    let summary = match out.outcome {
        Some(DriveOutcome::Cancelled(summary)) => summary,
        _ => {
            let status = active.driver.status();
            DriveSummary {
                frames: status.frames,
                distance_m: status.distance_m,
                replans: status.replans,
                jumps: status.jumps,
                last_position: status.position,
            }
        }
    };
    if !crate::server::take_abandoned(&active.reply) {
        let _ = active.reply.send(Response::ok(
            active.id,
            json!({
                "arrived": false,
                "cancelled": true,
                "frames": summary.frames,
                "distance_m": summary.distance_m,
                "replans": summary.replans,
                "jumps": summary.jumps,
                "track": track_str,
            }),
        ));
    }
    Ok(json!({
        "cancelled": true,
        "frames": summary.frames,
        "distance_m": summary.distance_m,
    }))
}

/// Fixed-step steering pass. Runs before [`regia_input::InputSet::Evaluation`] so injected action
/// values are evaluated on the same fixed step. Idle when no drive is active.
pub fn step_driver(world: &mut World) {
    let _span = tracing::debug_span!("play_driver_step").entered();
    let active = world
        .get_resource_mut::<PlayDriverHost>()
        .and_then(|mut host| host.active.take());
    let Some(mut active) = active else {
        return;
    };

    let Some(player) = find_player_entity(world) else {
        let out = active.driver.cancel();
        let _ = inject_commands(world, &out.commands);
        let _ = finalize_track(world, &mut active.driver, active.record_path.as_ref());
        if !crate::server::take_abandoned(&active.reply) {
            let _ = active.reply.send(Response::err(
                active.id,
                RpcError::not_found(
                    "player entity disappeared during playtest.drive",
                    "keep the player entity alive while driving",
                ),
            ));
        }
        return;
    };

    let pos = entity_position(world, player).unwrap_or(active.driver.status().position);
    let vel = player_velocity(world, player);
    let yaw = active_camera_yaw(world);
    let goal_pos = resolve_goal_position(world, &active.goal, pos)
        .unwrap_or_else(|_| active.driver.status().goal_position);

    let input = DriveStepInput {
        position: pos,
        velocity: vel,
        camera_yaw: yaw,
        goal_position: goal_pos,
    };

    let out = active
        .driver
        .step(&input, |from, to| find_nav_path(world, from, to));

    let _ = inject_commands(world, &out.commands);

    if active.record_path.is_some()
        && let Some(mut detect) = world.get_resource_mut::<PlayDetect>()
    {
        detect.set_recording(out.recording_offset_ms);
    }

    let Some(outcome) = out.outcome else {
        if let Some(mut host) = world.get_resource_mut::<PlayDriverHost>() {
            host.active = Some(active);
        }
        return;
    };

    let frame = world.get_resource::<Time>().map_or(0, Time::frame_count);
    let track_str = finalize_track(world, &mut active.driver, active.record_path.as_ref());

    if crate::server::take_abandoned(&active.reply) {
        return;
    }

    match outcome {
        DriveOutcome::Arrived(summary) => {
            let _ = active.reply.send(Response::ok(
                active.id,
                json!({
                    "arrived": true,
                    "cancelled": false,
                    "frames": summary.frames,
                    "distance_m": summary.distance_m,
                    "replans": summary.replans,
                    "jumps": summary.jumps,
                    "track": track_str,
                }),
            ));
        }
        DriveOutcome::Timeout(summary) => {
            let finding = emit_driver_soft_lock(
                world,
                frame,
                player,
                format!(
                    "player driver timed out after {} frames at [{:.2}, {:.2}, {:.2}]",
                    summary.frames, summary.last_position.x, summary.last_position.y, summary.last_position.z,
                ),
            );
            let error = drive_failure(
                "drive_timeout",
                format!("playtest.drive timed out after {} frames", summary.frames),
                "increase timeout_frames or check for obstacles along the path",
                &summary,
                finding,
                track_str,
            );
            let _ = active.reply.send(Response::err(active.id, error));
        }
        DriveOutcome::Stuck(summary) => {
            let finding = emit_driver_soft_lock(
                world,
                frame,
                player,
                format!(
                    "player driver stuck after {} failed re-plans at [{:.2}, {:.2}, {:.2}]",
                    regia_framework::play_driver::MAX_FAILED_REPLANS,
                    summary.last_position.x,
                    summary.last_position.y,
                    summary.last_position.z,
                ),
            );
            let error = drive_failure(
                "drive_stuck",
                "playtest.drive stuck after three failed re-plans".to_string(),
                "check that the goal is reachable on the navmesh and unobstructed by colliders",
                &summary,
                finding,
                track_str,
            );
            let _ = active.reply.send(Response::err(active.id, error));
        }
        DriveOutcome::Cancelled(summary) => {
            let _ = active.reply.send(Response::ok(
                active.id,
                json!({
                    "arrived": false,
                    "cancelled": true,
                    "frames": summary.frames,
                    "distance_m": summary.distance_m,
                    "replans": summary.replans,
                    "jumps": summary.jumps,
                    "track": track_str,
                }),
            ));
        }
    }
}

fn idle_status() -> Value {
    json!({
        "active": false,
        "frames": 0,
        "distance_m": 0.0,
        "replans": 0,
        "jumps": 0,
        "position": Value::Null,
        "goal": Value::Null,
        "remaining_m": Value::Null,
        "waypoints_left": 0,
        "recording": false,
    })
}

fn v3(v: Vec3) -> Value {
    json!([v.x, v.y, v.z])
}

fn drive_busy() -> RpcError {
    RpcError::new(
        protocol::INVALID_REQUEST,
        "drive_busy",
        "a playtest.drive session is already running",
        "wait for the active drive to finish or call playtest.drive_cancel",
    )
}

fn drive_no_navmesh() -> RpcError {
    RpcError::new(
        protocol::NOT_FOUND,
        "drive_no_navmesh",
        "no navmesh in this world; refusing to walk a straight line",
        "build or load a NavMesh or NavTileCache before calling playtest.drive",
    )
}

fn drive_failure(
    code: &str,
    message: String,
    hint: &str,
    summary: &DriveSummary,
    finding: Option<Value>,
    track: Option<String>,
) -> RpcError {
    RpcError {
        code: protocol::INVALID_REQUEST,
        message,
        data: Some(json!({
            "code": code,
            "hint": hint,
            "last_position": v3(summary.last_position),
            "frames": summary.frames,
            "distance_m": summary.distance_m,
            "replans": summary.replans,
            "jumps": summary.jumps,
            "finding": finding,
            "track": track,
        })),
    }
}

fn action_map_error(error: ActionMapError) -> RpcError {
    RpcError::invalid_params(error.to_string())
}

fn emit_driver_soft_lock(world: &mut World, frame: u64, player: Entity, text: String) -> Option<Value> {
    let mut detect = world.get_resource_mut::<PlayDetect>()?;
    let finding =
        detect.record_soft_lock(frame, FindingSubject::Entity(player.to_bits().to_string()), text)?;
    Some(crate::play_detect::finding_json(&finding))
}

fn finalize_track(
    world: &mut World,
    driver: &mut PlayDriver,
    record_path: Option<&PathBuf>,
) -> Option<String> {
    if let Some(mut detect) = world.get_resource_mut::<PlayDetect>()
        && record_path.is_some()
    {
        detect.set_recording(None);
    }
    let path = record_path?;
    let track = driver.take_track()?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(err) = track.write_atomic(path) {
        tracing::warn!(
            target: "regia_agent",
            "playtest.drive: writing key track {}: {err}",
            path.display()
        );
        return None;
    }
    Some(path.display().to_string())
}

fn inject_commands(world: &mut World, commands: &[ActionCommand]) -> Result<(), RpcError> {
    if commands.is_empty() {
        return Ok(());
    }
    let frame = world.get_resource::<Time>().map_or(0, Time::frame_count);
    let actions: Vec<Value> = commands
        .iter()
        .map(|cmd| {
            json!({
                "action": cmd.action,
                "value": [cmd.value.x, cmd.value.y, cmd.value.z],
                "at_frame": frame,
                "duration_frames": 1,
            })
        })
        .collect();
    let _ = crate::playtest::inject_input(world, &json!({ "actions": actions }))?;
    Ok(())
}

fn parse_goal(params: &Value) -> Result<(GoalSpec, String), RpcError> {
    let Some(goal) = crate::params::opt_object(params, "goal")? else {
        return Err(RpcError::invalid_params(
            "`goal` object ({entity}, {position: [x,y,z]}, or {tag}) is required",
        ));
    };
    let has_entity = goal.contains_key("entity") && !goal["entity"].is_null();
    let has_pos = goal.contains_key("position") && !goal["position"].is_null();
    let has_tag = goal.contains_key("tag") && !goal["tag"].is_null();
    let count = usize::from(has_entity) + usize::from(has_pos) + usize::from(has_tag);
    if count != 1 {
        return Err(RpcError::invalid_params(
            "`goal` must specify exactly one of `entity`, `position`, or `tag`",
        ));
    }
    if has_entity {
        let bits = crate::params::opt_u64(goal, "entity")?
            .ok_or_else(|| RpcError::wrong_type("goal.entity", "an entity id"))?;
        let entity = Entity::try_from_bits(bits)
            .ok_or_else(|| RpcError::invalid_params("`goal.entity` is not a valid entity id"))?;
        return Ok((GoalSpec::Entity(entity), format!("entity_{bits}")));
    }
    if has_pos {
        let pos = parse_vec3(goal, "position")?;
        return Ok((
            GoalSpec::Position(pos),
            format!("pos_{:.1}_{:.1}_{:.1}", pos.x, pos.y, pos.z),
        ));
    }
    let tag = crate::params::opt_str(goal, "tag")?
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::invalid_params("`goal.tag` must be a non-empty string"))?;
    Ok((GoalSpec::Tag(tag.to_string()), tag.to_string()))
}

fn parse_vec3(object: &Map<String, Value>, key: &str) -> Result<Vec3, RpcError> {
    let Some(arr) = crate::params::opt_array(object, key)? else {
        return Err(RpcError::wrong_type(key, "a [x, y, z] array"));
    };
    if arr.len() != 3 {
        return Err(RpcError::invalid_params(format!(
            "`{key}` must be a 3-element array [x, y, z]"
        )));
    }
    let mut coords = [0.0f32; 3];
    for (slot, item) in coords.iter_mut().zip(arr.iter()) {
        let Some(v) = item.as_f64().filter(|v| v.is_finite()) else {
            return Err(RpcError::invalid_params(format!(
                "`{key}` elements must be finite numbers"
            )));
        };
        *slot = v as f32;
    }
    Ok(Vec3::from_array(coords))
}

fn parse_timeout(params: &Value) -> Result<u32, RpcError> {
    match crate::params::opt_u64(params, "timeout_frames")? {
        None => Ok(DEFAULT_TIMEOUT_FRAMES),
        Some(n) if (1..=MAX_TIMEOUT_FRAMES).contains(&n) => Ok(n as u32),
        Some(_) => Err(RpcError::invalid_params(format!(
            "`timeout_frames` must be an integer in 1..={MAX_TIMEOUT_FRAMES}"
        ))),
    }
}

fn parse_action_overrides(params: &Value) -> Result<ActionOverrides, RpcError> {
    let Some(actions) = crate::params::opt_object(params, "actions")? else {
        return Ok(ActionOverrides::default());
    };
    let mut out = ActionOverrides::default();
    if let Some(move_val) = actions.get("move") {
        match move_val {
            Value::Null => {}
            Value::String(name) => {
                if name.is_empty() {
                    return Err(RpcError::invalid_params("`actions.move` must not be empty"));
                }
                out.move_action = Some(name.clone());
            }
            Value::Object(obj) => {
                out.forward = opt_non_empty_str(obj, "forward")?;
                out.back = opt_non_empty_str(obj, "back")?;
                out.left = opt_non_empty_str(obj, "left")?;
                out.right = opt_non_empty_str(obj, "right")?;
                out.jump = opt_non_empty_str(obj, "jump")?;
                out.interact = opt_non_empty_str(obj, "interact")?;
            }
            _ => {
                return Err(RpcError::wrong_type(
                    "actions.move",
                    "a string or an object {forward, back, left, right, jump?, interact?}",
                ));
            }
        }
    }
    if let Some(v) = opt_non_empty_str(actions, "forward")? {
        out.forward = Some(v);
    }
    if let Some(v) = opt_non_empty_str(actions, "back")? {
        out.back = Some(v);
    }
    if let Some(v) = opt_non_empty_str(actions, "left")? {
        out.left = Some(v);
    }
    if let Some(v) = opt_non_empty_str(actions, "right")? {
        out.right = Some(v);
    }
    if let Some(v) = opt_non_empty_str(actions, "jump")? {
        out.jump = Some(v);
    }
    if let Some(v) = opt_non_empty_str(actions, "interact")? {
        out.interact = Some(v);
    }
    Ok(out)
}

fn opt_non_empty_str(object: &Map<String, Value>, key: &str) -> Result<Option<String>, RpcError> {
    match crate::params::opt_str(object, key)? {
        None => Ok(None),
        Some("") => Err(RpcError::invalid_params(format!("`{key}` must not be empty"))),
        Some(value) => Ok(Some(value.to_string())),
    }
}

fn parse_then(params: &Value) -> Result<Option<String>, RpcError> {
    match crate::params::opt_str(params, "then")? {
        None => Ok(None),
        Some("") => Err(RpcError::invalid_params("`then` must not be empty")),
        Some(value) => Ok(Some(value.to_string())),
    }
}

fn parse_record_path(world: &World, params: &Value) -> Result<Option<PathBuf>, RpcError> {
    let Some(raw) = crate::params::opt_str(params, "record")? else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Err(RpcError::invalid_params("`record` must not be empty"));
    }
    crate::req_path::allowed_path(world, "record", raw).map(Some)
}

fn resolve_then_action(
    world: &World,
    action_map: &DriverActionMap,
    then_raw: Option<&str>,
) -> Result<Option<String>, RpcError> {
    let Some(raw) = then_raw else {
        return Ok(None);
    };
    let config = world.resource::<regia_input::InputConfig>();
    if raw.eq_ignore_ascii_case("interact") {
        if let Some(mapped) = &action_map.interact {
            return Ok(Some(mapped.clone()));
        }
        if config.kind(raw).is_some() {
            return Ok(Some(raw.to_string()));
        }
        return Err(RpcError::invalid_params(
            "`then: \"interact\"` requested, but no interact action was found in InputConfig; pass actions.interact",
        ));
    }
    if config.kind(raw).is_some() {
        return Ok(Some(raw.to_string()));
    }
    Err(RpcError::invalid_params(format!(
        "`then` action `{raw}` is not declared in InputConfig"
    )))
}

fn has_navmesh(world: &World) -> bool {
    if let Some(mesh) = world.get_resource::<NavMesh>()
        && !mesh.polys.is_empty()
    {
        return true;
    }
    if let Some(cache) = world.get_resource::<NavTileCache>()
        && !cache.query().mesh.polys.is_empty()
    {
        return true;
    }
    false
}

fn find_nav_path(world: &World, start: Vec3, end: Vec3) -> Option<Vec<Vec3>> {
    if let Some(mesh) = world.get_resource::<NavMesh>() {
        let query = NavQuery {
            mesh,
            obstacles: world.get_resource::<NavObstacles>(),
        };
        return query
            .find_path(start, end, NAV_QUERY_EXTENTS)
            .map(|path| path.waypoints);
    }
    if let Some(cache) = world.get_resource::<NavTileCache>() {
        return cache
            .query()
            .find_path(start, end, NAV_QUERY_EXTENTS)
            .map(|path| path.waypoints);
    }
    None
}

fn find_player_entity(world: &mut World) -> Option<Entity> {
    if let Some(entity) = crate::play_detect::player_entity(world) {
        return Some(entity);
    }
    {
        let mut rigs = world.query::<&regia_framework::camera::ChaseCamera>();
        if let Some(target) = rigs
            .iter(world)
            .map(|chase| chase.target)
            .find(|entity| *entity != Entity::PLACEHOLDER && world.get_entity(*entity).is_ok())
        {
            return Some(target);
        }
    }
    let mut named = world.query::<(Entity, &Name, &Transform)>();
    named
        .iter(world)
        .find(|(_, name, _)| {
            name.as_str().eq_ignore_ascii_case("player1") || name.as_str().eq_ignore_ascii_case("player")
        })
        .map(|(entity, _, _)| entity)
}

fn entity_position(world: &World, entity: Entity) -> Option<Vec3> {
    world
        .get::<GlobalTransform>(entity)
        .map(|gt| Vec3::from(gt.0.translation))
        .or_else(|| world.get::<Transform>(entity).map(|t| t.translation))
}

fn player_velocity(world: &World, entity: Entity) -> Vec3 {
    if let Some(vel) = world.get::<regia_physics::Velocity>(entity) {
        return vel.linear;
    }
    if let Some(state) = world.get::<CharacterState>(entity) {
        return state.velocity;
    }
    Vec3::ZERO
}

fn active_camera_yaw(world: &mut World) -> f32 {
    let mut rigs = world.query::<&CameraRig>();
    rigs.iter(world).next().map_or(0.0, |rig| rig.yaw)
}

fn resolve_goal_position(world: &mut World, goal: &GoalSpec, player_pos: Vec3) -> Result<Vec3, RpcError> {
    match goal {
        GoalSpec::Position(pos) => Ok(*pos),
        GoalSpec::Entity(entity) => entity_position(world, *entity).ok_or_else(|| {
            RpcError::not_found(
                format!(
                    "goal entity {} does not exist or has no Transform",
                    entity.to_bits()
                ),
                "pass an existing entity id with a Transform",
            )
        }),
        GoalSpec::Tag(tag_name) => {
            let parsed_tag = Tag::new(tag_name).ok();
            let mut best: Option<(f32, Vec3)> = None;
            {
                let mut query = world.query::<(Entity, &TagContainer)>();
                let matches: Vec<Entity> = query
                    .iter(world)
                    .filter(|(_, tags)| {
                        parsed_tag.is_some_and(|tag| tags.has(tag))
                            || tags.names().contains(&tag_name.as_str())
                    })
                    .map(|(entity, _)| entity)
                    .collect();
                for entity in matches {
                    if let Some(pos) = entity_position(world, entity) {
                        let dist_sq = (pos - player_pos).length_squared();
                        if best.is_none_or(|(best_sq, _)| dist_sq < best_sq) {
                            best = Some((dist_sq, pos));
                        }
                    }
                }
            }
            best.map(|(_, pos)| pos).ok_or_else(|| {
                RpcError::not_found(
                    format!("no entity with tag `{tag_name}` and a Transform"),
                    "attach TagContainer containing the tag and a Transform to the goal entity",
                )
            })
        }
    }
}

fn fixed_step_ms(world: &World) -> u64 {
    let hz = world.get_resource::<FixedTime>().map_or(60.0, |ft| ft.hz);
    if !hz.is_finite() || hz <= 0.0 {
        return 16;
    }
    ((1000.0 / hz).round() as u64).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_framework::character::{Character, CharacterInput, CharacterMovement};
    use regia_input::prelude::*;
    use regia_nav::NavMeshBuilder;

    fn code(error: &RpcError) -> Option<&str> {
        error.data.as_ref().and_then(|d| d["code"].as_str())
    }

    fn flat_navmesh(half: f32) -> NavMesh {
        let floor = [
            [
                Vec3::new(-half, 0.0, -half),
                Vec3::new(half, 0.0, -half),
                Vec3::new(half, 0.0, half),
            ],
            [
                Vec3::new(-half, 0.0, -half),
                Vec3::new(half, 0.0, half),
                Vec3::new(-half, 0.0, half),
            ],
        ];
        NavMeshBuilder::default().build(&floor).expect("navmesh")
    }

    fn test_config() -> InputConfig {
        InputConfig::new()
            .action("Move", ActionKind::Axis2D)
            .action("Jump", ActionKind::Button)
            .action("Interact", ActionKind::Button)
            .binding(Binding::new(
                "Move",
                InputSource::keys2d("KeyW", "KeyS", "KeyA", "KeyD"),
            ))
            .binding(Binding::new("Jump", InputSource::key("Space")))
            .binding(Binding::new("Interact", InputSource::key("KeyE")))
    }

    #[test]
    fn refuses_without_navmesh_with_drive_no_navmesh() {
        let mut world = World::new();
        let (tx, _rx) = crossbeam_channel::unbounded();
        match drive(
            &mut world,
            &json!({ "goal": { "position": [0.0, 0.0, -5.0] } }),
            Value::from(1),
            tx,
        ) {
            Outcome::Done(Err(err)) => {
                assert_eq!(code(&err), Some("drive_no_navmesh"));
                crate::contract::assert_listed("playtest.drive", "drive_no_navmesh");
            }
            other => panic!(
                "expected drive_no_navmesh, got {:?}",
                std::mem::discriminant(&other)
            ),
        }
    }

    #[test]
    fn status_and_cancel_when_idle_match_schema() {
        let mut world = World::new();
        let status = drive_status(&mut world).expect("status");
        crate::contract::assert_result_named("playtest.drive_status", &status);
        assert_eq!(status["active"], false);

        let cancelled = drive_cancel(&mut world).expect("cancel");
        crate::contract::assert_result_named("playtest.drive_cancel", &cancelled);
        assert_eq!(cancelled["cancelled"], false);
    }

    #[test]
    fn busy_and_cancel_release_held_actions() {
        let mut app = App::new();
        app.add_plugins((
            MinimalPlugins,
            InputPlugin::new(test_config()).without_os_keymap(),
        ))
        .insert_resource(flat_navmesh(12.0));
        install(&mut app);
        app.world_mut().spawn((
            Transform::from_translation(Vec3::new(0.0, 0.9, 0.0)),
            Character,
            CharacterMovement::default(),
            CharacterInput::default(),
            CharacterState::default(),
        ));
        let (tx1, rx1) = crossbeam_channel::unbounded();
        let outcome = drive(
            app.world_mut(),
            &json!({ "goal": { "position": [0.0, 0.0, -8.0] } }),
            Value::from(1),
            tx1,
        );
        assert!(matches!(outcome, Outcome::Deferred));

        let status = drive_status(app.world_mut()).expect("status");
        crate::contract::assert_result_named("playtest.drive_status", &status);
        assert_eq!(status["active"], true);

        let (tx2, _rx2) = crossbeam_channel::unbounded();
        match drive(
            app.world_mut(),
            &json!({ "goal": { "position": [1.0, 0.0, -2.0] } }),
            Value::from(2),
            tx2,
        ) {
            Outcome::Done(Err(err)) => {
                assert_eq!(code(&err), Some("drive_busy"));
                crate::contract::assert_listed("playtest.drive", "drive_busy");
            }
            _ => panic!("expected drive_busy"),
        }

        let cancelled = drive_cancel(app.world_mut()).expect("cancel");
        crate::contract::assert_result_named("playtest.drive_cancel", &cancelled);
        assert_eq!(cancelled["cancelled"], true);

        let resp = rx1.try_recv().expect("cancelled response");
        let body = resp.result.expect("ok result");
        crate::contract::assert_result_named("playtest.drive", &body);
        assert_eq!(body["arrived"], false);
        assert_eq!(body["cancelled"], true);
    }
}
