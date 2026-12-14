// SPDX-License-Identifier: MPL-2.0
//! Physics v2 ragdolls on the agent protocol (`book/agents/ragdoll-v2.md`, ADR-14307).
//!
//! - `ragdoll.spawn_from_skeleton { bones?, asset_ron?, position?, stabilize? }`: spawns a physics
//!   v2 ragdoll from an inline skeleton (or a default 14-bone humanoid skeleton) and optional RON
//!   asset into [`RagdollV2World`], returning `{ id, part_count, parts, mode, stabilized, state_hash }`.
//! - `ragdoll.set_strength { id, strength?, mode?, steps?, solver? }`: sets uniform (`0..=1`) or per-bone
//!   (`{ "<bone>": 0..=1 }`) motor strength and optional drive mode (`"full"`, `"powered"`,
//!   `"kinematic"`, `"get_up"`), optional island substeps/hierarchy priorities, and `steps`
//!   fixed ticks (`1/60 s`).
//! - `ragdoll.part_poses { id }`: reads world-space position, orientation, velocities, sleep state,
//!   hierarchy depth, and motor strength for every part of ragdoll `id`.

use regia_animation::skeleton::{LocalBind, Skeleton};
use regia_core::math::{Mat4, Quat, Vec3};
use regia_ecs::prelude::*;
use regia_phys_core::solver::schedule::SubstepMultiplier;
use regia_physics::ragdoll_v2::{RagdollV2Asset, RagdollV2Error, RagdollV2Mode, RagdollV2World};
use serde_json::{Value, json};

use crate::anim_montage::{invalid, missing};
use crate::protocol::RpcError;

/// Maximum fixed steps allowed in a single `ragdoll.set_strength` call.
const MAX_STEPS: u64 = 600;
/// Fixed step duration (s).
const STEP_DT: f32 = 1.0 / 60.0;

fn default_humanoid_skeleton() -> Skeleton {
    let entries: &[(&str, Option<u32>, [f32; 3])] = &[
        ("pelvis", None, [0.0, 0.96, 0.0]),
        ("lower_torso", Some(0), [0.0, 0.20, 0.0]),
        ("upper_torso", Some(1), [0.0, 0.22, 0.0]),
        ("head", Some(2), [0.0, 0.28, 0.0]),
        ("upper_arm_l", Some(2), [-0.30, 0.06, 0.0]),
        ("lower_arm_l", Some(4), [-0.26, 0.0, 0.0]),
        ("upper_arm_r", Some(2), [0.30, 0.06, 0.0]),
        ("lower_arm_r", Some(6), [0.26, 0.0, 0.0]),
        ("upper_leg_l", Some(0), [-0.11, -0.24, 0.0]),
        ("lower_leg_l", Some(8), [0.0, -0.38, 0.0]),
        ("foot_l", Some(9), [0.0, -0.26, 0.05]),
        ("upper_leg_r", Some(0), [0.11, -0.24, 0.0]),
        ("lower_leg_r", Some(11), [0.0, -0.38, 0.0]),
        ("foot_r", Some(12), [0.0, -0.26, 0.05]),
    ];
    let n = entries.len();
    Skeleton {
        joint_names: entries.iter().map(|(name, _, _)| (*name).to_string()).collect(),
        parents: entries.iter().map(|(_, p, _)| *p).collect(),
        bind_pose: entries
            .iter()
            .map(|(_, _, t)| LocalBind {
                translation: Vec3::from_array(*t),
                rotation: Quat::IDENTITY,
                scale: Vec3::ONE,
            })
            .collect(),
        inverse_bind_matrices: vec![Mat4::IDENTITY; n],
        sockets: Vec::new(),
    }
}

fn read_vec3(v: &Value, code: &'static str, what: &str) -> Result<Vec3, RpcError> {
    let arr = v
        .as_array()
        .filter(|a| a.len() == 3)
        .ok_or_else(|| invalid(code, format!("{what} must be a 3-number array [x, y, z]")))?;
    let mut out = [0.0_f32; 3];
    for (i, item) in arr.iter().enumerate() {
        let f = item
            .as_f64()
            .map(|n| n as f32)
            .filter(|n| n.is_finite())
            .ok_or_else(|| invalid(code, format!("{what}[{i}] must be a finite number")))?;
        out[i] = f;
    }
    Ok(Vec3::from_array(out))
}

fn read_quat(v: &Value, code: &'static str, what: &str) -> Result<Quat, RpcError> {
    let arr = v
        .as_array()
        .filter(|a| a.len() == 4)
        .ok_or_else(|| invalid(code, format!("{what} must be a 4-number quaternion [x, y, z, w]")))?;
    let mut out = [0.0_f32; 4];
    for (i, item) in arr.iter().enumerate() {
        let f = item
            .as_f64()
            .map(|n| n as f32)
            .filter(|n| n.is_finite())
            .ok_or_else(|| invalid(code, format!("{what}[{i}] must be a finite number")))?;
        out[i] = f;
    }
    let q = Quat::from_xyzw(out[0], out[1], out[2], out[3]);
    let norm_squared = ((out[0] * out[0] + out[1] * out[1]) + out[2] * out[2]) + out[3] * out[3];
    if !norm_squared.is_finite() || norm_squared <= 1e-8 {
        return Err(invalid(code, format!("{what} must be a non-zero quaternion")));
    }
    // Normalize once through the core bridge so inline and direct skeletons use the same arithmetic.
    Ok(q)
}

fn parse_skeleton(value: &Value) -> Result<Skeleton, RpcError> {
    let arr = value
        .as_array()
        .filter(|a| !a.is_empty())
        .ok_or_else(|| invalid("ragdoll_v2_bad_skeleton", "`bones` must be a non-empty array"))?;

    let mut joint_names = Vec::with_capacity(arr.len());
    let mut raw_parents: Vec<Option<Value>> = Vec::with_capacity(arr.len());
    let mut bind_pose = Vec::with_capacity(arr.len());

    for (idx, entry) in arr.iter().enumerate() {
        let obj = entry.as_object().ok_or_else(|| {
            invalid(
                "ragdoll_v2_bad_skeleton",
                format!("bones[{idx}] must be an object"),
            )
        })?;
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                invalid(
                    "ragdoll_v2_bad_skeleton",
                    format!("bones[{idx}].name must be a non-empty string"),
                )
            })?;
        joint_names.push(name.to_string());
        raw_parents.push(obj.get("parent").cloned());

        let translation = match obj.get("translation") {
            Some(v) => read_vec3(v, "ragdoll_v2_bad_skeleton", &format!("bones[{idx}].translation"))?,
            None => Vec3::ZERO,
        };
        let rotation = match obj.get("rotation") {
            Some(v) => read_quat(v, "ragdoll_v2_bad_skeleton", &format!("bones[{idx}].rotation"))?,
            None => Quat::IDENTITY,
        };
        bind_pose.push(LocalBind {
            translation,
            rotation,
            scale: Vec3::ONE,
        });
    }

    let mut parents = Vec::with_capacity(arr.len());
    for (idx, raw) in raw_parents.into_iter().enumerate() {
        let parent = match raw {
            None | Some(Value::Null) => None,
            Some(Value::Number(n)) => {
                let p = n.as_u64().ok_or_else(|| {
                    invalid(
                        "ragdoll_v2_bad_skeleton",
                        format!("bones[{idx}].parent index must be a non-negative integer"),
                    )
                })? as usize;
                if p >= idx {
                    return Err(invalid(
                        "ragdoll_v2_bad_skeleton",
                        format!("bones[{idx}].parent ({p}) must precede bone {idx}"),
                    ));
                }
                Some(p as u32)
            }
            Some(Value::String(name)) => {
                let p = joint_names.iter().position(|n| n == &name).ok_or_else(|| {
                    invalid(
                        "ragdoll_v2_bad_skeleton",
                        format!("bones[{idx}].parent {name:?} does not exist"),
                    )
                })?;
                if p >= idx {
                    return Err(invalid(
                        "ragdoll_v2_bad_skeleton",
                        format!("bones[{idx}].parent {name:?} must precede bone {idx}"),
                    ));
                }
                Some(p as u32)
            }
            Some(_) => {
                return Err(invalid(
                    "ragdoll_v2_bad_skeleton",
                    format!("bones[{idx}].parent must be null, a bone name, or a bone index"),
                ));
            }
        };
        parents.push(parent);
    }

    let skeleton = Skeleton {
        joint_names,
        parents,
        bind_pose,
        inverse_bind_matrices: vec![Mat4::IDENTITY; arr.len()],
        sockets: Vec::new(),
    };
    skeleton
        .validate()
        .map_err(|e| invalid("ragdoll_v2_bad_skeleton", e.to_string()))?;
    Ok(skeleton)
}

fn read_id(params: &Value) -> Result<u64, RpcError> {
    params
        .get("id")
        .and_then(Value::as_u64)
        .filter(|&id| id > 0)
        .ok_or_else(|| {
            missing(
                "ragdoll_v2_not_found",
                "`id` must be a positive integer returned by ragdoll.spawn_from_skeleton",
                "spawn a ragdoll first with ragdoll.spawn_from_skeleton",
            )
        })
}

/// `ragdoll.spawn_from_skeleton`: spawn a physics v2 ragdoll from a skeleton and optional RON asset.
pub fn spawn_from_skeleton(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let skeleton = match params.get("bones") {
        Some(v) => parse_skeleton(v)?,
        None => default_humanoid_skeleton(),
    };

    let position = match params.get("position") {
        Some(v) => read_vec3(v, "ragdoll_v2_bad_position", "`position`")?,
        None => Vec3::new(0.0, 1.0, 0.0),
    };

    let mut asset = match params.get("asset_ron") {
        Some(v) => {
            let src = v
                .as_str()
                .ok_or_else(|| invalid("ragdoll_v2_bad_asset", "`asset_ron` must be a string"))?;
            RagdollV2Asset::from_ron_str(src).map_err(|e| invalid("ragdoll_v2_bad_asset", e.to_string()))?
        }
        None => RagdollV2Asset::from_skeleton_defaults(&skeleton),
    };

    if let Some(stab) = params.get("stabilize") {
        asset.stabilize = stab
            .as_bool()
            .ok_or_else(|| invalid("ragdoll_v2_bad_asset", "`stabilize` must be a boolean"))?;
    }

    if world.get_resource::<RagdollV2World>().is_none() {
        world.insert_resource(RagdollV2World::default());
    }
    let mut rw = world.resource_mut::<RagdollV2World>();
    let id = rw
        .spawn_from_skeleton(&skeleton, &asset, position)
        .map_err(|e| invalid("ragdoll_v2_spawn_failed", e.to_string()))?;
    let parts = rw.part_names(id).map(<[String]>::to_vec).unwrap_or_default();
    let mode = rw.mode_name(id).unwrap_or("full");
    let state_hash = format!("{:#018x}", rw.state_hash());

    Ok(json!({
        "id": id,
        "part_count": parts.len(),
        "parts": parts,
        "mode": mode,
        "stabilized": asset.stabilize,
        "state_hash": state_hash,
    }))
}

fn solver_json(rw: &RagdollV2World, id: u64) -> Result<Value, RpcError> {
    let s = rw
        .solver_schedule(id)
        .map_err(|e| invalid("ragdoll_v2_bad_solver", e.to_string()))?;
    Ok(json!({"substep_multiplier":s.substep_multiplier.factor(),
        "effective_multiplier":s.effective_multiplier.factor(),"joint_priorities":s.joint_priorities,
        "overflow_constraints":s.overflow_constraints}))
}

/// `ragdoll.set_strength`: set motor strength, drive mode, island scheduling, or fixed steps.
pub fn set_strength(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let id = read_id(params)?;
    let (multiplier, priorities) = if let Some(solver) = params.get("solver") {
        let obj = solver
            .as_object()
            .ok_or_else(|| invalid("ragdoll_v2_bad_solver", "`solver` must be an object"))?;
        if obj.keys().any(|k| k != "substep_multiplier" && k != "priorities") {
            return Err(invalid("ragdoll_v2_bad_solver", "unknown solver setting"));
        }
        let multiplier = match obj.get("substep_multiplier") {
            None => None,
            Some(v) => Some(match v.as_u64() {
                Some(1) => SubstepMultiplier::One,
                Some(2) => SubstepMultiplier::Two,
                Some(4) => SubstepMultiplier::Four,
                _ => {
                    return Err(invalid(
                        "ragdoll_v2_bad_solver",
                        "`substep_multiplier` must be 1, 2 or 4",
                    ));
                }
            }),
        };
        let priorities = obj
            .get("priorities")
            .map(|v| {
                v.as_bool()
                    .ok_or_else(|| invalid("ragdoll_v2_bad_solver", "`priorities` must be a boolean"))
            })
            .transpose()?;
        (multiplier, priorities)
    } else {
        (None, None)
    };

    let mut uniform: Option<f32> = None;
    let mut per_part: Vec<(String, f32)> = Vec::new();
    if let Some(v) = params.get("strength") {
        if let Some(n) = v.as_f64() {
            let s = n as f32;
            if !s.is_finite() || !(0.0..=1.0).contains(&s) {
                return Err(invalid(
                    "ragdoll_v2_bad_strength",
                    "`strength` must be a finite number in 0..=1",
                ));
            }
            uniform = Some(s);
        } else if let Some(obj) = v.as_object() {
            if obj.is_empty() {
                return Err(invalid(
                    "ragdoll_v2_bad_strength",
                    "`strength` object must name at least one bone",
                ));
            }
            for (bone, val) in obj {
                let s = val
                    .as_f64()
                    .map(|n| n as f32)
                    .filter(|n| n.is_finite() && (0.0..=1.0).contains(n))
                    .ok_or_else(|| {
                        invalid(
                            "ragdoll_v2_bad_strength",
                            format!("`strength.{bone}` must be a finite number in 0..=1"),
                        )
                    })?;
                per_part.push((bone.clone(), s));
            }
        } else {
            return Err(invalid(
                "ragdoll_v2_bad_strength",
                "`strength` must be a number in 0..=1 or an object { bone: 0..=1 }",
            ));
        }
    }

    let mode = match params.get("mode") {
        None => None,
        Some(v) => match v.as_str() {
            Some("full") => Some(RagdollV2Mode::Full),
            Some("powered") => Some(RagdollV2Mode::Powered),
            Some("kinematic") => Some(RagdollV2Mode::Kinematic),
            Some("get_up") => Some(RagdollV2Mode::GetUp),
            _ => {
                return Err(invalid(
                    "ragdoll_v2_bad_mode",
                    "`mode` must be \"full\", \"powered\", \"kinematic\", or \"get_up\"",
                ));
            }
        },
    };

    let steps = match params.get("steps") {
        None => 0u64,
        Some(v) => v.as_u64().filter(|&n| n <= MAX_STEPS).ok_or_else(|| {
            invalid(
                "ragdoll_v2_bad_steps",
                format!("`steps` must be an integer in 0..={MAX_STEPS}"),
            )
        })?,
    };

    let Some(mut rw) = world.get_resource_mut::<RagdollV2World>() else {
        return Err(missing(
            "ragdoll_v2_not_found",
            format!("no physics v2 ragdoll with id {id}"),
            "spawn a ragdoll with ragdoll.spawn_from_skeleton first",
        ));
    };

    // Validate solver handles before applying strength so a rejected combined edit is atomic.
    rw.solver_schedule(id).map_err(|e| match e {
        RagdollV2Error::NotFound(_) => {
            missing("ragdoll_v2_not_found", e.to_string(), "spawn a ragdoll first")
        }
        _ => invalid("ragdoll_v2_bad_solver", e.to_string()),
    })?;
    rw.set_strength(id, uniform, &per_part, mode)
        .map_err(|e| match e {
            RagdollV2Error::NotFound(_) => missing(
                "ragdoll_v2_not_found",
                e.to_string(),
                "spawn a ragdoll with ragdoll.spawn_from_skeleton first",
            ),
            RagdollV2Error::UnknownBone(_) => invalid("ragdoll_v2_unknown_bone", e.to_string()),
            other => invalid("ragdoll_v2_bad_strength", other.to_string()),
        })?;

    rw.set_solver_schedule(id, multiplier, priorities)
        .map_err(|e| invalid("ragdoll_v2_bad_solver", e.to_string()))?;
    for _ in 0..steps {
        rw.step(STEP_DT);
    }

    let names = rw.part_names(id).map(<[String]>::to_vec).unwrap_or_default();
    let strengths = rw.strengths(id).map(<[f32]>::to_vec).unwrap_or_default();
    let mode_str = rw.mode_name(id).unwrap_or("full");
    let state_hash = format!("{:#018x}", rw.state_hash());

    let strength_rows: Vec<Value> = names
        .iter()
        .zip(strengths.iter())
        .map(|(n, &s)| json!({ "name": n, "strength": s }))
        .collect();

    Ok(json!({
        "id": id,
        "mode": mode_str,
        "strengths": strength_rows,
        "solver": solver_json(&rw,id)?,
        "state_hash": state_hash,
    }))
}

/// `ragdoll.part_poses`: read world-space poses, velocities, depths, and strengths of every part.
pub fn part_poses(world: &World, params: &Value) -> Result<Value, RpcError> {
    let id = read_id(params)?;
    let Some(rw) = world.get_resource::<RagdollV2World>() else {
        return Err(missing(
            "ragdoll_v2_not_found",
            format!("no physics v2 ragdoll with id {id}"),
            "spawn a ragdoll with ragdoll.spawn_from_skeleton first",
        ));
    };
    let poses = rw.part_poses(id).map_err(|e| {
        missing(
            "ragdoll_v2_not_found",
            e.to_string(),
            "spawn a ragdoll with ragdoll.spawn_from_skeleton first",
        )
    })?;
    let mode_str = rw.mode_name(id).unwrap_or("full");
    let state_hash = format!("{:#018x}", rw.state_hash());

    let parts_json: Vec<Value> = poses
        .iter()
        .map(|p| {
            json!({
                "name": p.name,
                "part_index": p.part_index,
                "depth": p.depth,
                "position": p.position,
                "rotation": p.rotation,
                "linear_velocity": p.linear_velocity,
                "angular_velocity": p.angular_velocity,
                "awake": p.awake,
                "strength": p.strength,
            })
        })
        .collect();

    Ok(json!({
        "id": id,
        "mode": mode_str,
        "part_count": parts_json.len(),
        "solver": solver_json(rw,id)?,
        "state_hash": state_hash,
        "parts": parts_json,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn solver_settings_round_trip_and_invalid_request_is_atomic() {
        let mut world = World::new();
        let spawned = spawn_from_skeleton(&mut world, &json!({})).expect("spawn");
        let id = spawned["id"].as_u64().expect("id");
        let before = part_poses(&world, &json!({"id":id})).expect("poses");
        let error = set_strength(
            &mut world,
            &json!({"id":id,"strength":0.5,
            "solver":{"substep_multiplier":3,"priorities":true}}),
        )
        .expect_err("invalid multiplier");
        assert_eq!(
            error.data.as_ref().and_then(|d| d["error_code"].as_str()),
            Some("ragdoll_v2_bad_solver")
        );
        assert_eq!(before, part_poses(&world, &json!({"id":id})).expect("unchanged"));
        let updated = set_strength(
            &mut world,
            &json!({"id":id,
            "solver":{"substep_multiplier":4,"priorities":true},"steps":2}),
        )
        .expect("schedule");
        assert_eq!(updated["solver"]["substep_multiplier"], json!(4));
        assert_eq!(updated["solver"]["effective_multiplier"], json!(4));
        let poses = part_poses(&world, &json!({"id":id})).expect("readback");
        assert_eq!(updated["solver"], poses["solver"]);
        assert!(
            poses["solver"]["joint_priorities"]
                .as_array()
                .expect("priorities")
                .iter()
                .any(|p| p.as_u64().expect("priority") > 0)
        );
        assert_ne!(before["state_hash"], poses["state_hash"]);
    }

    #[test]
    fn spawn_set_strength_and_read_part_poses_round_trip() {
        let mut world = World::new();
        let spawned = spawn_from_skeleton(
            &mut world,
            &json!({
                "bones": [
                    { "name": "pelvis", "translation": [0.0, 1.0, 0.0] },
                    { "name": "torso", "parent": "pelvis", "translation": [0.0, 0.3, 0.0] },
                    { "name": "head", "parent": "torso", "translation": [0.0, 0.28, 0.0] }
                ],
                "position": [0.0, 0.5, 0.0],
                "stabilize": true
            }),
        )
        .expect("spawn");
        let id = spawned["id"].as_u64().expect("id");
        assert_eq!(spawned["part_count"], json!(3));
        assert_eq!(spawned["stabilized"], json!(true));

        let updated = set_strength(
            &mut world,
            &json!({
                "id": id,
                "strength": { "torso": 0.75, "head": 1.0 },
                "mode": "powered",
                "steps": 10
            }),
        )
        .expect("set_strength");
        assert_eq!(updated["mode"], json!("powered"));

        let poses = part_poses(&world, &json!({ "id": id })).expect("part_poses");
        assert_eq!(poses["part_count"], json!(3));
        let parts = poses["parts"].as_array().expect("parts array");
        assert_eq!(parts[0]["name"], json!("pelvis"));
        assert_eq!(parts[0]["depth"], json!(0));
        assert_eq!(parts[1]["name"], json!("torso"));
        assert_eq!(parts[1]["depth"], json!(1));
        assert_eq!(parts[2]["name"], json!("head"));
        assert_eq!(parts[2]["depth"], json!(2));
        assert!((parts[2]["strength"].as_f64().expect("strength") - 1.0).abs() < 1e-6);

        // Unknown bone error code check.
        let err = set_strength(
            &mut world,
            &json!({ "id": id, "strength": { "nonexistent": 0.5 } }),
        )
        .expect_err("unknown bone");
        assert_eq!(
            err.data.as_ref().and_then(|d| d["error_code"].as_str()),
            Some("ragdoll_v2_unknown_bone")
        );
    }
}
