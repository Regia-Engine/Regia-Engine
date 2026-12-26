// SPDX-License-Identifier: MPL-2.0
//! The `anim.retarget_live` target: the untrusted parameters of one live retarget session as one
//! JSON object `{ "start": <params>, "push": [<params>, …] }`.
//!
//! `load` runs `anim.retarget_live_start`, each push and `anim.retarget_live_stop` on a world
//! with two demo rigs; the rigs and the session number are filled in, so mutations reach the
//! solver instead of stopping at an unknown entity. Every answer must be a result or a refusal
//! whose `data.code` the method's contract lists (or a universal code), and every returned pose
//! must be finite; anything else is a bug. The canonical re-encoding is the parsed object.

use std::sync::Arc;

use regia_animation::components::{Animator, spawn_skeleton};
use regia_animation::demo_rig::{DemoGait, DemoRig, demo_humanoid, demo_locomotion};
use regia_ecs::prelude::World;
use serde_json::{Value, json};

use super::{BUG_PREFIX, FuzzInput, FuzzTarget};
use crate::anim_retarget_live::{push, start, stop};
use crate::protocol::RpcError;

/// Most pushes one input makes.
const PUSHES: usize = 4;
/// Most poses one push solves; a larger count that the method would accept is cut to it, one it
/// refuses is passed through.
const POSES: usize = 4;

fn fixture() -> String {
    json!({
        "start": { "solver": "WholeBody", "foot_plant": true, "look_back": 1.0 },
        "push": [
            { "clip": "walk", "time": 0.1, "frames": 2, "dt": 0.016_666_668 },
            { "poses": [{ "dt": 0.01, "rotations": [[0.0, 0.0, 0.0, 1.0], null], "translations": [[0.0, 1.0, 0.0]] }] }
        ]
    })
    .to_string()
}

/// `params` as an object with `key` set; anything but an object is passed through.
fn with(params: &Value, key: &str, value: Value) -> Value {
    let mut params = params.clone();
    if let Value::Object(fields) = &mut params {
        fields.insert(key.into(), value);
    }
    params
}

/// Cuts an accepted number of poses to [`POSES`].
fn capped(mut params: Value) -> Value {
    if let Some(poses) = params.get_mut("poses").and_then(Value::as_array_mut)
        && poses.len() as u64 <= crate::anim_retarget_live::MAX_POSES
    {
        poses.truncate(POSES);
    }
    if let Some(frames) = params.get_mut("frames")
        && let Some(n) = frames.as_u64()
        && n <= crate::anim_retarget_live::MAX_POSES
    {
        *frames = json!(n.min(POSES as u64));
    }
    params
}

/// Checks one answer against `method`'s contract; `None` for a refusal the contract lists.
fn check(method: &str, answer: Result<Value, RpcError>) -> Result<Option<Value>, String> {
    let error = match answer {
        Ok(value) => {
            // A number that is not finite serializes as null.
            for part in ["rotations", "translations"] {
                let rows = value["pose"][part].as_array().into_iter().flatten();
                if rows
                    .flat_map(|row| row.as_array().into_iter().flatten())
                    .any(|v| !v.is_number())
                {
                    return Err(format!("{BUG_PREFIX}{method} returned a pose that is not finite"));
                }
            }
            return Ok(Some(value));
        }
        Err(error) => error,
    };
    let code = error
        .data
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let listed = crate::contract::contract(method).is_some_and(|c| c.errors.contains(&code))
        || crate::contract::UNIVERSAL_ERRORS.contains(&code);
    if !listed {
        return Err(format!(
            "{BUG_PREFIX}{method} answered {code:?} outside its contract: {}",
            error.message
        ));
    }
    Ok(None)
}

/// The walking source and the smaller target the session runs on.
fn world() -> Result<(World, Value, Value), String> {
    let mut world = World::new();
    let mut rig = |size: f32, animated: bool| -> Result<Value, String> {
        let skeleton = demo_humanoid(&DemoRig {
            size,
            ..DemoRig::default()
        })
        .ok_or_else(|| "demo humanoid rig failed".to_string())?;
        let walk = demo_locomotion(&skeleton, &DemoGait::standard())
            .into_iter()
            .nth(1);
        let binding = spawn_skeleton(&mut world, Arc::new(skeleton));
        let mut entity = world.spawn(binding);
        if let (true, Some(walk)) = (animated, walk) {
            entity.insert(Animator::single(walk, true));
        }
        Ok(json!(entity.id().to_bits()))
    };
    let (source, target) = (rig(1.0, true)?, rig(0.8, false)?);
    Ok((world, source, target))
}

fn load(text: &str) -> Result<String, String> {
    let value: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let fields = value.as_object().ok_or("the input must be an object")?;
    if let Some(key) = fields.keys().find(|k| !matches!(k.as_str(), "start" | "push")) {
        return Err(format!("unknown section `{key}`"));
    }
    let empty = json!({});
    let pushes = match fields.get("push") {
        None => &[][..],
        Some(list) => list.as_array().ok_or("`push` must be a list")?.as_slice(),
    };
    let (mut world, source, target) = world()?;
    let begin = with(
        &with(fields.get("start").unwrap_or(&empty), "source", source),
        "target",
        target,
    );
    let mut accepted = true;
    let session = match check("anim.retarget_live_start", start(&mut world, &begin))? {
        Some(started) => started["session"].clone(),
        None => return Err("the session refused its parameters".into()),
    };
    for params in pushes.iter().take(PUSHES) {
        let params = capped(with(params, "session", session.clone()));
        accepted &= check("anim.retarget_live_push", push(&mut world, &params))?.is_some();
    }
    accepted &= check(
        "anim.retarget_live_stop",
        stop(&mut world, &json!({ "session": session })),
    )?
    .is_some();
    if !accepted {
        return Err("a push refused its parameters".into());
    }
    serde_json::to_string(&value).map_err(|e| e.to_string())
}

pub(super) fn targets() -> Vec<FuzzTarget> {
    vec![FuzzTarget {
        name: "anim.retarget_live",
        format: None,
        format_version: 0,
        round_trip: true,
        input: FuzzInput::Text { fixture, load },
    }]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fixture_runs_a_session_and_bad_poses_are_refused_in_contract() {
        let canonical = load(&fixture()).expect("fixture loads");
        assert_eq!(load(&canonical).expect("canonical loads"), canonical);
        for bad in [
            json!({ "start": { "look_back": 1e30 } }),
            json!({ "start": [] }),
            json!({ "push": [{ "clip": "walk", "frames": 100_000 }] }),
            json!({ "push": [{ "poses": [{ "rotations": [[1e300, 0, 0, 0]] }] }] }),
            json!({ "push": [{ "poses": [{ "dt": -1.0, "rotations": [] }] }] }),
        ] {
            let refused = load(&bad.to_string()).expect_err("refused");
            assert!(!refused.starts_with(BUG_PREFIX), "{bad}: {refused}");
        }
    }
}
