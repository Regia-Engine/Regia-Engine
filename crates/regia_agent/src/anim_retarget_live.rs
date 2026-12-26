// SPDX-License-Identifier: MPL-2.0
//! Live retargeting on the agent protocol (`book/agents/bvh-import.md`,
//! `docs/specs/85-retarget-crowds.md` § 4): `anim.retarget_live_start` opens a session from one
//! rig onto another, `anim.retarget_live_push` feeds it poses in order and returns the newest
//! retargeted pose, `anim.retarget_live_stop` flushes the last pose and ends the session.
//!
//! A target rig without an `Animator` is posed as well: its joint entities get the returned pose.

use std::sync::Arc;

use regia_animation::{
    AnimationClip, Animator, LivePose, LiveRetargetSettings, LiveRetargeter, LiveStatus, Pose, Skeleton,
    SkinnedMesh,
};
use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3};
use regia_scene::Transform;
use serde_json::{Value, json};

use crate::anim_crowd::{clip_of, coded, setup_of, skeleton_of, solver_name};
use crate::protocol::{self, RpcError};

/// Most sessions open at once.
pub(crate) const MAX_SESSIONS: usize = 4;
/// Most poses one push takes.
pub(crate) const MAX_POSES: u64 = 240;
/// Longest time step of one pose, seconds.
pub(crate) const MAX_DT: f64 = 1.0;
/// Longest joint translation a pose may carry, meters.
const MAX_OFFSET: f32 = 100_000.0;

/// The open sessions of `anim.retarget_live_start`.
#[derive(Resource, Default)]
struct LiveSessions {
    next: u64,
    open: Vec<Session>,
}

struct Session {
    id: u64,
    source: Entity,
    target: Entity,
    live: LiveRetargeter,
    /// The newest retargeted pose.
    out: Pose,
    pushed: u64,
}

fn unknown_session(id: &Value) -> RpcError {
    coded(
        protocol::NOT_FOUND,
        "unknown_live_session",
        format!("no live retarget session {id}"),
    )
}

fn bad_pose(message: impl std::fmt::Display) -> RpcError {
    coded(protocol::INVALID_PARAMS, "bad_live_pose", message)
}

fn bad_look_back() -> RpcError {
    coded(
        protocol::INVALID_PARAMS,
        "bad_look_back",
        "`look_back` must be a number of seconds from 0 to 30",
    )
}

/// `anim.retarget_live_start { source, target, setup?, solver?, foot_plant?, look_back? }`.
pub fn start(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (source_entity, source) = skeleton_of(world, params, "source")?;
    let (target_entity, target) = skeleton_of(world, params, "target")?;
    let setup = setup_of(params)?;
    let mut settings = LiveRetargetSettings::default();
    if let Some(value) = params.get("look_back").filter(|v| !v.is_null()) {
        let seconds = value
            .as_f64()
            .filter(|s| (0.0..=30.0).contains(s))
            .ok_or_else(bad_look_back)?;
        settings.look_back = seconds as f32;
    }
    let rt = setup
        .build(&source, &target)
        .map_err(|e| coded(protocol::INVALID_PARAMS, e.code(), &e))?;
    let mut sessions = world.get_resource_or_insert_with(LiveSessions::default);
    if sessions.open.len() >= MAX_SESSIONS {
        return Err(coded(
            protocol::INVALID_PARAMS,
            "too_many_live_sessions",
            format!("{MAX_SESSIONS} live retarget sessions are open"),
        ));
    }
    let id = sessions.next;
    sessions.next += 1;
    let mapped = rt.mapped_joints();
    let solver = rt.solver();
    let foot_plant = rt.foot_plant();
    let live = LiveRetargeter::new(rt, settings);
    let latency = live.latency_frames();
    sessions.open.push(Session {
        id,
        source: source_entity,
        target: target_entity,
        live,
        out: target.bind_pose_pose(),
        pushed: 0,
    });
    Ok(json!({
        "session": id,
        "source_joints": source.joint_names,
        "target_joints": target.joint_names,
        "mapped_joints": mapped,
        "solver": solver_name(solver),
        "foot_plant": foot_plant,
        "latency_frames": latency,
    }))
}

/// One frame of input: the pose, which joints it has, its time step.
struct Frame {
    pose: Pose,
    valid: Option<Vec<bool>>,
    dt: f32,
}

fn dt_of(value: Option<&Value>) -> Result<f32, RpcError> {
    match value {
        None | Some(Value::Null) => Ok(1.0 / 60.0),
        Some(v) => v
            .as_f64()
            .filter(|s| (0.0..=MAX_DT).contains(s))
            .map(|s| s as f32)
            .ok_or_else(|| bad_pose("`dt` must be seconds from 0 to 1")),
    }
}

/// `N` finite numbers.
fn numbers<const N: usize>(value: &Value) -> Option<[f32; N]> {
    let list = value.as_array().filter(|a| a.len() == N)?;
    let mut out = [0.0f32; N];
    for (slot, v) in out.iter_mut().zip(list) {
        *slot = v.as_f64()? as f32;
    }
    out.iter().all(|v| v.is_finite()).then_some(out)
}

/// One entry of `poses`: a local rotation per source joint (null: lost), and optionally a local
/// translation per joint (null: the bind translation).
fn frame_of(skeleton: &Skeleton, value: &Value) -> Result<Frame, RpcError> {
    let count = skeleton.len();
    let list = |key: &str| match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(list)) if list.len() <= count => Ok(Some(list)),
        Some(_) => Err(bad_pose(format!(
            "`{key}` must be an array of at most {count} entries, one per source joint"
        ))),
    };
    let rotations = list("rotations")?.ok_or_else(|| bad_pose("a pose needs `rotations`"))?;
    let mut pose = skeleton.bind_pose_pose();
    let mut valid = vec![false; count];
    for (j, entry) in rotations.iter().enumerate().filter(|(_, e)| !e.is_null()) {
        let q = numbers::<4>(entry)
            .map(Quat::from_array)
            .filter(|q| (1e-6..=1e6).contains(&q.length_squared()))
            .ok_or_else(|| bad_pose(format!("rotation {j} must be a quaternion [x, y, z, w] or null")))?;
        pose.rotations[j] = q.normalize();
        valid[j] = true;
    }
    for (j, entry) in list("translations")?
        .into_iter()
        .flatten()
        .enumerate()
        .filter(|(_, e)| !e.is_null())
    {
        pose.translations[j] = numbers::<3>(entry)
            .map(Vec3::from_array)
            .filter(|t| t.length_squared() <= MAX_OFFSET * MAX_OFFSET)
            .ok_or_else(|| {
                bad_pose(format!(
                    "translation {j} must be [x, y, z] within {MAX_OFFSET} m, or null"
                ))
            })?;
    }
    Ok(Frame {
        pose,
        valid: Some(valid),
        dt: dt_of(value.get("dt"))?,
    })
}

/// `frames` poses of `clip`, from `time` on, `dt` seconds apart.
fn clip_frames(skeleton: &Skeleton, clip: &AnimationClip, params: &Value) -> Result<Vec<Frame>, RpcError> {
    let dt = dt_of(params.get("dt"))?;
    let time = match params.get("time") {
        None | Some(Value::Null) => 0.0,
        Some(v) => v
            .as_f64()
            .filter(|t| t.is_finite() && *t >= 0.0)
            .ok_or_else(|| bad_pose("`time` must be seconds, 0 or more"))? as f32,
    };
    let frames = match params.get("frames") {
        None | Some(Value::Null) => 1,
        Some(v) => v
            .as_u64()
            .filter(|n| (1..=MAX_POSES).contains(n))
            .ok_or_else(|| bad_pose(format!("`frames` must be 1 to {MAX_POSES}")))?,
    };
    Ok((0..frames)
        .map(|k| {
            let mut pose = skeleton.bind_pose_pose();
            clip.sample_pose((time + k as f32 * dt).min(clip.duration.max(0.0)), &mut pose);
            Frame {
                pose,
                valid: None,
                dt,
            }
        })
        .collect())
}

/// Writes `pose` to the joint entities of `target` unless an `Animator` drives them.
fn apply_to_rig(world: &mut World, target: Entity, pose: &Pose) -> bool {
    let Ok(entity) = world.get_entity(target) else {
        return false;
    };
    if entity.contains::<Animator>() {
        return false;
    }
    let Some(joints) = entity.get::<SkinnedMesh>().map(|m| m.joints.clone()) else {
        return false;
    };
    let locals = pose.translations.iter().zip(&pose.rotations).zip(&pose.scales);
    for (joint, ((&translation, &rotation), &scale)) in joints.into_iter().zip(locals) {
        if let Some(mut transform) = world.get_mut::<Transform>(joint) {
            *transform = Transform {
                translation,
                rotation,
                scale,
            };
        }
    }
    true
}

fn pose_json(pose: &Pose) -> Value {
    json!({
        "rotations": pose.rotations.iter().map(|q| q.to_array()).collect::<Vec<_>>(),
        "translations": pose.translations.iter().map(|t| t.to_array()).collect::<Vec<_>>(),
    })
}

fn session_index(sessions: &LiveSessions, params: &Value) -> Result<usize, RpcError> {
    let given = params.get("session").unwrap_or(&Value::Null);
    let id = given.as_u64().ok_or_else(|| unknown_session(given))?;
    sessions
        .open
        .iter()
        .position(|s| s.id == id)
        .ok_or_else(|| unknown_session(given))
}

/// `anim.retarget_live_push { session, poses? | clip?, time?, frames?, dt? }`. Every pose is
/// checked before the first one is pushed.
pub fn push(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let Some(sessions) = world.get_resource::<LiveSessions>() else {
        return Err(unknown_session(params.get("session").unwrap_or(&Value::Null)));
    };
    let index = session_index(sessions, params)?;
    let session = &sessions.open[index];
    let (source_entity, target) = (session.source, session.target);
    let skeleton = Arc::new(session.live.retargeter().source().clone());
    let frames = match (params.get("poses"), params.get("clip")) {
        (Some(Value::Array(poses)), None | Some(Value::Null)) => {
            if poses.is_empty() || poses.len() as u64 > MAX_POSES {
                return Err(bad_pose(format!("`poses` must hold 1 to {MAX_POSES} poses")));
            }
            poses
                .iter()
                .map(|p| frame_of(&skeleton, p))
                .collect::<Result<Vec<_>, _>>()?
        }
        (None | Some(Value::Null), Some(Value::String(name))) => {
            let clip = clip_of(world, source_entity, name)?;
            clip_frames(&skeleton, &clip, params)?
        }
        _ => {
            return Err(bad_pose(
                "give either `poses` (an array) or `clip` (a clip name of the source rig)",
            ));
        }
    };
    let mut status = LiveStatus::default();
    let (pose, pushed) = {
        let mut sessions = world.resource_mut::<LiveSessions>();
        let session = &mut sessions.open[index];
        for frame in &frames {
            let input = LivePose {
                pose: &frame.pose,
                valid: frame.valid.as_deref(),
                dt: frame.dt,
            };
            status = session.live.push(&input, &mut session.out);
        }
        session.pushed += frames.len() as u64;
        (session.out.clone(), session.pushed)
    };
    let applied = apply_to_rig(world, target, &pose);
    Ok(json!({
        "session": params["session"],
        "pushed": pushed,
        "frame": status.frame,
        "missing": status.missing,
        "latency_s": status.latency,
        "applied": applied,
        "pose": pose_json(&pose),
    }))
}

/// `anim.retarget_live_stop { session }`.
pub fn stop(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let Some(mut sessions) = world.get_resource_mut::<LiveSessions>() else {
        return Err(unknown_session(params.get("session").unwrap_or(&Value::Null)));
    };
    let index = session_index(&sessions, params)?;
    let mut session = sessions.open.remove(index);
    let last = session.live.finish(&mut session.out);
    let applied = last.is_some() && apply_to_rig(world, session.target, &session.out);
    Ok(json!({
        "session": session.id,
        "pushed": session.pushed,
        "frame": last.and_then(|s| s.frame),
        "applied": applied,
        "pose": last.map(|_| pose_json(&session.out)),
    }))
}

#[cfg(test)]
mod tests {
    use regia_animation::components::spawn_skeleton;
    use regia_animation::demo_rig::{DemoGait, DemoRig, demo_humanoid, demo_locomotion};

    use super::*;

    fn reason(err: &RpcError) -> &str {
        err.data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("")
    }

    /// A walking source rig and a smaller, unanimated target.
    fn rigs(world: &mut World) -> (Entity, Entity) {
        let mut spawn = |size: f32, animated: bool| {
            let skeleton = demo_humanoid(&DemoRig {
                size,
                ..DemoRig::default()
            })
            .expect("rig");
            let walk = demo_locomotion(&skeleton, &DemoGait::standard())
                .into_iter()
                .nth(1)
                .expect("walk");
            let binding = spawn_skeleton(world, Arc::new(skeleton));
            let mut entity = world.spawn(binding);
            if animated {
                entity.insert(Animator::single(walk, true));
            }
            entity.id()
        };
        (spawn(1.0, true), spawn(0.8, false))
    }

    #[test]
    fn a_session_retargets_pushed_poses_and_poses_the_target() {
        let mut world = World::new();
        let (source, target) = rigs(&mut world);
        let started = start(
            &mut world,
            &json!({
                "source": source.to_bits(), "target": target.to_bits(),
                "solver": "WholeBody", "foot_plant": true, "look_back": 1.0,
            }),
        )
        .expect("starts");
        assert_eq!(started["solver"], "WholeBody");
        assert_eq!(started["latency_frames"], json!(1));
        let session = started["session"].clone();

        // One pose waits for its successor; ten more bring the answer to the one before the last.
        let first = push(&mut world, &json!({ "session": session, "clip": "walk" })).expect("pushes");
        assert_eq!(first["frame"], Value::Null);
        let next = push(
            &mut world,
            &json!({ "session": session, "clip": "walk", "time": 0.02, "frames": 10 }),
        )
        .expect("pushes");
        assert_eq!((&next["frame"], &next["pushed"]), (&json!(9), &json!(11)));
        assert_eq!(next["applied"], json!(true));
        let joints = world.get::<SkinnedMesh>(target).expect("rig").joints.clone();
        for (j, joint) in joints.iter().enumerate() {
            let written = world.get::<Transform>(*joint).expect("joint").rotation;
            let told = numbers::<4>(&next["pose"]["rotations"][j]).expect("rotation");
            assert!(written.angle_between(Quat::from_array(told)) < 1e-3, "joint {j}");
        }

        // Raw rotations with a lost joint.
        let count = started["source_joints"].as_array().expect("names").len();
        let mut rotations = vec![json!([0.0, 0.0, 0.0, 1.0]); count];
        rotations[count - 1] = Value::Null;
        let raw = push(
            &mut world,
            &json!({ "session": session, "poses": [{ "dt": 0.0125, "rotations": rotations }] }),
        )
        .expect("pushes");
        assert_eq!(raw["missing"], json!(1));

        let stopped = stop(&mut world, &json!({ "session": session })).expect("stops");
        assert_eq!((&stopped["frame"], &stopped["pushed"]), (&json!(11), &json!(12)));
        let err = push(&mut world, &json!({ "session": session, "clip": "walk" })).expect_err("ended");
        assert_eq!(reason(&err), "unknown_live_session");
    }

    #[test]
    fn refused_calls_name_their_reason() {
        let mut world = World::new();
        let (source, target) = rigs(&mut world);
        let base = json!({ "source": source.to_bits(), "target": target.to_bits() });
        let with = |key: &str, value: Value| {
            let mut params = base.clone();
            params[key] = value;
            params
        };
        for (params, code) in [
            (with("solver", json!("Magic")), "bad_solver"),
            (with("foot_plant", json!("yes")), "bad_foot_plant"),
            (with("look_back", json!(-1)), "bad_look_back"),
            (with("setup", json!("(format_version: 9)")), "bad_setup"),
        ] {
            assert_eq!(reason(&start(&mut world, &params).expect_err(code)), code);
        }
        let none = push(&mut world, &json!({ "session": 0 })).expect_err("none open");
        assert_eq!(reason(&none), "unknown_live_session");

        for _ in 0..MAX_SESSIONS {
            start(&mut world, &base).expect("starts");
        }
        let full = start(&mut world, &base).expect_err("full");
        assert_eq!(reason(&full), "too_many_live_sessions");
        for params in [
            json!({ "session": 0 }),
            json!({ "session": 0, "poses": [] }),
            json!({ "session": 0, "poses": [{}] }),
            json!({ "session": 0, "poses": [{ "rotations": [[0, 0, 0, 0]] }] }),
            json!({ "session": 0, "poses": [{ "rotations": [], "dt": -1 }] }),
            json!({ "session": 0, "clip": "walk", "frames": 0 }),
        ] {
            let err = push(&mut world, &params).expect_err("bad pose");
            assert_eq!(reason(&err), "bad_live_pose", "{params}");
        }
        let err = push(&mut world, &json!({ "session": 0, "clip": "swim" })).expect_err("no clip");
        assert_eq!(reason(&err), "unknown_clip");
        // A refused push leaves the session as it was.
        let fine = push(&mut world, &json!({ "session": 0, "clip": "walk" })).expect("pushes");
        assert_eq!(fine["pushed"], json!(1));
    }
}
