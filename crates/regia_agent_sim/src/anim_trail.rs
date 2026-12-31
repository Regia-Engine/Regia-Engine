// SPDX-License-Identifier: MPL-2.0
//! `anim.trail`: the motion trail of a rig's joints over a frame range (ADR-11447,
//! ADR-11679, `book/agents/anim-viewport-tools.md`).
//!
//! The trail evaluates one clip of the rig's animator at every frame with
//! `regia_animation::anim_tools::motion_trails_with` (the clip sampled over the bind pose, then
//! forward kinematics), so each point is the joint's exact position at that frame. In `"world"`
//! space each sampled frame pins root motion with the clip's `RootMotionMode` before multiplying
//! by the entity's `GlobalTransform` so the trail matches the posed mesh (refusing `bad_setting`
//! when `GlobalTransform` is absent); `"model"` space keeps raw unpinned clip motion. A graph
//! animator's state machines, transitions and inertialization carry state from frame to frame, so
//! the trail does not run the graph: it evaluates one clip of the animator's library, which is a
//! pure function of the time. Nothing in the world changes.

use regia_animation::anim_tools::{
    AnimToolError, TrailSpace, clip_fps, motion_trails_with, resolve_trail_range,
};
use regia_animation::{Animator, AnimatorSource, RootMotionMode, SkinnedMesh};
use regia_app::prelude::*;
use regia_scene::GlobalTransform;
use serde_json::{Value, json};

use crate::protocol::RpcError;

/// Most joints one `anim.trail` call may name.
pub const MAX_TRAIL_BONES: usize = 64;

/// The `data.reason` codes `anim.trail` refuses with (besides `F0003` for a missing entity or
/// animator).
pub const TRAIL_ERROR_CODES: [&str; 6] = [
    "no_skeleton",
    "unknown_joint",
    "unknown_clip",
    "clip_required",
    "bad_range",
    "bad_setting",
];

/// `F0002` with `data.reason` = `reason`.
fn refused(reason: &str, message: impl Into<String>) -> RpcError {
    let mut error = RpcError::invalid_params(message);
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("reason".into(), json!(reason));
        data.insert("hint".into(), json!("see book/agents/anim-viewport-tools.md"));
    }
    error
}

fn tool_error(e: AnimToolError) -> RpcError {
    refused(e.code, e.message)
}

fn frame_param(params: &Value, name: &str) -> Result<Option<u32>, RpcError> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|f| u32::try_from(f).ok())
            .map(Some)
            .ok_or_else(|| refused("bad_range", format!("`{name}` must be a frame number >= 0"))),
    }
}

/// `anim.trail { entity, bones, from?, to?, clip?, space? }`.
pub fn trail(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = crate::scene::entity_from(params)?;
    let bones: Vec<String> = match params.get("bones") {
        Some(Value::Array(items)) if !items.is_empty() => items
            .iter()
            .map(|b| b.as_str().map(str::to_string))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| refused("bad_setting", "`bones` must be an array of joint names"))?,
        _ => {
            return Err(refused(
                "bad_setting",
                "`bones` (a non-empty array of joint names) is required",
            ));
        }
    };
    if bones.len() > MAX_TRAIL_BONES {
        return Err(refused(
            "bad_setting",
            format!("at most {MAX_TRAIL_BONES} bones per call"),
        ));
    }
    let world_space = match crate::params::opt_str(params, "space")? {
        None | Some("world") => true,
        Some("model") => false,
        Some(other) => {
            return Err(refused(
                "bad_setting",
                format!("`space` is \"world\" or \"model\", not {other:?}"),
            ));
        }
    };
    let clip_name = crate::params::opt_str(params, "clip")?;
    if world.get_entity(entity).is_err() {
        return Err(RpcError::not_found(
            format!("entity {} does not exist", entity.to_bits()),
            "list animated rigs with anim.list",
        ));
    }
    let animator = world.get::<Animator>(entity).ok_or_else(|| {
        RpcError::not_found(
            format!("entity {} has no Animator", entity.to_bits()),
            "list animated rigs with anim.list",
        )
    })?;
    let Some(skeleton) = world
        .get::<SkinnedMesh>(entity)
        .map(|m| std::sync::Arc::clone(&m.skeleton))
    else {
        return Err(refused(
            "no_skeleton",
            format!("entity {} has no SkinnedMesh skeleton", entity.to_bits()),
        ));
    };
    let clip = match (&animator.source, clip_name) {
        (AnimatorSource::SingleClip { clip, .. }, None) => std::sync::Arc::clone(clip),
        (AnimatorSource::SingleClip { clip, .. }, Some(name)) if clip.name == name => {
            std::sync::Arc::clone(clip)
        }
        (AnimatorSource::Graph { clips, .. }, Some(name)) => clips
            .get(name)
            .cloned()
            .ok_or_else(|| refused("unknown_clip", format!("the animator has no clip {name:?}")))?,
        (AnimatorSource::Graph { clips, .. }, None) => {
            let mut names: Vec<&str> = clips.names().collect();
            names.sort_unstable();
            if names.len() != 1 {
                return Err(refused(
                    "clip_required",
                    format!(
                        "the animator runs a graph over {} clips: name one with `clip` ({})",
                        names.len(),
                        names.join(", ")
                    ),
                ));
            }
            clips
                .get(names[0])
                .cloned()
                .ok_or_else(|| refused("unknown_clip", "the graph's clip is missing"))?
        }
        (AnimatorSource::SingleClip { .. }, Some(name)) => {
            return Err(refused(
                "unknown_clip",
                format!("the animator plays one clip, not {name:?}"),
            ));
        }
    };
    let mut joints = Vec::with_capacity(bones.len());
    for name in &bones {
        let joint = skeleton
            .joint_index(name)
            .ok_or_else(|| refused("unknown_joint", format!("the skeleton has no joint {name:?}")))?;
        joints.push(joint);
    }
    let fps = clip_fps(&clip);
    let from = frame_param(params, "from")?;
    let to = frame_param(params, "to")?;
    let (from, to) = resolve_trail_range(&clip, fps, from, to).map_err(tool_error)?;
    let space = if world_space {
        let Some(global) = world.get::<GlobalTransform>(entity) else {
            return Err(refused(
                "bad_setting",
                format!(
                    "entity {} has no GlobalTransform for world space: propagate transforms or pass space: \"model\"",
                    entity.to_bits()
                ),
            ));
        };
        let pin = clip
            .root_motion
            .as_ref()
            .map_or(RootMotionMode::None, |rm| rm.mode);
        TrailSpace {
            base: Some(regia_core::math::Mat4::from(global.0)),
            pin,
        }
    } else {
        TrailSpace::default()
    };
    let trails = motion_trails_with(&skeleton, &clip, &joints, from, to, fps, space).map_err(tool_error)?;
    let rows: Vec<Value> = trails
        .iter()
        .zip(&bones)
        .map(|(trail, name)| {
            json!({
                "name": name,
                "joint": trail.joint,
                "points": trail.points.iter().map(|p| json!({
                    "frame": p.frame,
                    "time": p.time,
                    "position": [p.position.x, p.position.y, p.position.z],
                    "key": p.key,
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    Ok(json!({
        "entity": entity.to_bits(),
        "clip": clip.name,
        "fps": fps,
        "from": from,
        "to": to,
        "space": if world_space { "world" } else { "model" },
        "bones": rows,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_animation::anim_tools::{frame_time, motion_trails};
    use regia_animation::clip::{AnimationClip, JointTrack, TrackCurve};
    use regia_animation::pose::translated;
    use regia_core::math::{Affine3A, Quat, Vec3};

    fn rig(world: &mut World) -> Entity {
        let skeleton = std::sync::Arc::new(
            regia_animation::Skeleton::from_local_bind(
                vec!["root".into(), "hand".into()],
                vec![None, Some(0)],
                vec![translated(Vec3::ZERO), translated(Vec3::new(0.0, 0.5, 0.0))],
            )
            .expect("valid skeleton"),
        );
        let mut clip = AnimationClip::empty("wave", 1.0);
        clip.sample_rate = 30.0;
        clip.tracks.push(JointTrack {
            joint: 0,
            translations: TrackCurve::Static(Vec3::ZERO),
            rotations: TrackCurve::Animated {
                times: vec![0.0, 0.5, 1.0],
                values: vec![Quat::IDENTITY, Quat::from_rotation_z(0.8), Quat::IDENTITY],
                exact_rotation: true,
            },
            scales: TrackCurve::Static(Vec3::ONE),
        });
        world
            .spawn((
                Animator::single(clip, true),
                SkinnedMesh {
                    skeleton,
                    joints: Vec::new(),
                },
                GlobalTransform(Affine3A::from_translation(Vec3::new(2.0, 0.0, 0.0))),
            ))
            .id()
    }

    /// `anim_tools_agent_roundtrip` (runtime half): `anim.trail` answers exactly what
    /// `motion_trails` computes for the same clip, joints and range, in world and model space.
    #[test]
    fn anim_tools_agent_roundtrip() {
        let mut app = App::new();
        let world = app.world_mut();
        let e = rig(world);
        let out = trail(
            world,
            &json!({ "entity": e.to_bits(), "bones": ["hand"], "from": 0, "to": 30 }),
        )
        .expect("trail");
        assert_eq!(out["clip"], json!("wave"));
        assert_eq!(out["to"], json!(30));
        let points = out["bones"][0]["points"].as_array().expect("points");
        assert_eq!(points.len(), 31);
        let animator = world.get::<Animator>(e).expect("animator");
        let AnimatorSource::SingleClip { clip, .. } = &animator.source else {
            panic!("single clip");
        };
        let skeleton = std::sync::Arc::clone(&world.get::<SkinnedMesh>(e).expect("mesh").skeleton);
        let base = regia_core::math::Mat4::from_translation(Vec3::new(2.0, 0.0, 0.0));
        let direct = motion_trails(&skeleton, clip, &[1], 0, 30, 30.0, Some(base)).expect("direct");
        for (row, point) in points.iter().zip(&direct[0].points) {
            assert_eq!(row["frame"], json!(point.frame));
            assert_eq!(row["key"], json!(point.key));
            let p = row["position"].as_array().expect("position");
            let got: Vec<f32> = p.iter().map(|v| v.as_f64().unwrap_or(f64::NAN) as f32).collect();
            assert_eq!(got, point.position.to_array().to_vec(), "frame {}", point.frame);
            assert_eq!(
                row["time"].as_f64().map(|t| t as f32),
                Some(frame_time(point.frame, 30.0))
            );
        }
        // The hand has no track of its own: no key flags. The root is keyed at frames 0, 15 and 30.
        assert!(points.iter().all(|p| p["key"] == json!(false)));
        let root = trail(
            world,
            &json!({ "entity": e.to_bits(), "bones": ["root"], "from": 0, "to": 30 }),
        )
        .expect("root trail");
        let keyed: Vec<u64> = root["bones"][0]["points"]
            .as_array()
            .expect("points")
            .iter()
            .filter(|p| p["key"] == json!(true))
            .filter_map(|p| p["frame"].as_u64())
            .collect();
        assert_eq!(keyed, [0, 15, 30]);
        // Model space drops the entity transform; the default range covers the whole clip.
        let model = trail(
            world,
            &json!({ "entity": e.to_bits(), "bones": ["hand"], "space": "model" }),
        )
        .expect("model trail");
        assert_eq!(model["bones"][0]["points"].as_array().map(Vec::len), Some(31));
        assert_eq!(model["bones"][0]["points"][0]["position"], json!([0.0, 0.5, 0.0]));

        // Refusals by reason code.
        let reason = |r: Result<Value, RpcError>| {
            r.err()
                .and_then(|e| e.data)
                .and_then(|d| d.get("reason").or_else(|| d.get("code")).cloned())
                .unwrap_or(Value::Null)
        };
        let bits = e.to_bits();
        assert_eq!(
            reason(trail(world, &json!({ "entity": bits, "bones": ["nope"] }))),
            json!("unknown_joint")
        );
        assert_eq!(
            reason(trail(world, &json!({ "entity": bits, "bones": [] }))),
            json!("bad_setting")
        );
        assert_eq!(
            reason(trail(
                world,
                &json!({ "entity": bits, "bones": ["hand"], "from": 9, "to": 3 })
            )),
            json!("bad_range")
        );
        assert_eq!(
            reason(trail(
                world,
                &json!({ "entity": bits, "bones": ["hand"], "clip": "run" })
            )),
            json!("unknown_clip")
        );
        assert_eq!(
            reason(trail(
                world,
                &json!({ "entity": bits, "bones": ["hand"], "space": "local" })
            )),
            json!("bad_setting")
        );
        let bare = world
            .spawn(Animator::single(AnimationClip::empty("x", 1.0), true))
            .id();
        assert_eq!(
            reason(trail(
                world,
                &json!({ "entity": bare.to_bits(), "bones": ["hand"] })
            )),
            json!("no_skeleton")
        );
        let none = world.spawn_empty().id();
        assert_eq!(
            reason(trail(
                world,
                &json!({ "entity": none.to_bits(), "bones": ["hand"] })
            )),
            json!("F0003")
        );
    }

    /// World-space `anim.trail` pins root motion like the runtime evaluator
    /// so it does not double-count root travel against the entity's `GlobalTransform`. Model space
    /// stays unpinned (raw clip motion).
    #[test]
    fn world_space_trail_pins_root_motion_to_match_posed_mesh() {
        use regia_animation::ParameterSet;
        use regia_animation::clip::{RootMotionMode, RootMotionTrack};
        use regia_animation::eval::{ClipLibrary, EvalContext, GraphInstance, evaluate_single_clip};
        use regia_animation::pose::Pose;

        let skeleton = std::sync::Arc::new(
            regia_animation::Skeleton::from_local_bind(
                vec!["root".into(), "hand".into()],
                vec![None, Some(0)],
                vec![translated(Vec3::ZERO), translated(Vec3::new(0.0, 0.5, 0.2))],
            )
            .expect("valid skeleton"),
        );

        let check_mode = |mode: RootMotionMode| {
            let mut clip = AnimationClip::empty("walk", 1.0);
            clip.sample_rate = 30.0;
            clip.tracks.push(JointTrack {
                joint: 0,
                translations: TrackCurve::Animated {
                    times: vec![0.0, 1.0],
                    values: vec![Vec3::ZERO, Vec3::new(0.0, 0.1, 1.4)],
                    exact_rotation: false,
                },
                rotations: TrackCurve::Animated {
                    times: vec![0.0, 1.0],
                    values: vec![Quat::IDENTITY, Quat::from_rotation_y(0.8)],
                    exact_rotation: true,
                },
                scales: TrackCurve::Static(Vec3::ONE),
            });
            clip.root_motion = Some(RootMotionTrack { joint: 0, mode });

            // Run the real runtime evaluator from t = 0 to t = 1.0 s.
            let mut instance = GraphInstance::Clip(Default::default());
            let lib = ClipLibrary::new();
            let params = ParameterSet::new();
            let sockets = std::collections::HashMap::new();
            let mut ctx = EvalContext::new(
                &skeleton,
                &lib,
                &params,
                1.0,
                Entity::PLACEHOLDER,
                &sockets,
                Vec::new(),
            );
            let mut eval_pose = Pose::default();
            evaluate_single_clip(&clip, false, &mut instance, &mut ctx, &mut eval_pose)
                .expect("evaluate single clip");
            let (rm_t, rm_r) = ctx.root_motion;
            let global = Affine3A::from_rotation_translation(rm_r, rm_t);
            let expected_globals = skeleton.globals(&eval_pose, Some(regia_core::math::Mat4::from(global)));

            let mut app = App::new();
            let world = app.world_mut();
            let e = world
                .spawn((
                    Animator::single(clip, false),
                    SkinnedMesh {
                        skeleton: std::sync::Arc::clone(&skeleton),
                        joints: Vec::new(),
                    },
                    GlobalTransform(global),
                ))
                .id();

            let out = trail(
                world,
                &json!({ "entity": e.to_bits(), "bones": ["root", "hand"], "space": "world" }),
            )
            .expect("world trail");
            assert_eq!(out["space"], json!("world"));
            for (bone_idx, joint) in [(0usize, 0usize), (1usize, 1usize)] {
                let last = out["bones"][bone_idx]["points"]
                    .as_array()
                    .expect("points")
                    .last()
                    .expect("frame 30");
                let pos = last["position"].as_array().expect("position");
                let got = Vec3::new(
                    pos[0].as_f64().expect("x") as f32,
                    pos[1].as_f64().expect("y") as f32,
                    pos[2].as_f64().expect("z") as f32,
                );
                let expected = expected_globals[joint].w_axis.truncate();
                assert!(
                    (got - expected).length() < 1e-5,
                    "mode {mode:?} joint {joint}: world trail {got:?} must match posed mesh {expected:?}"
                );
            }

            // Model space keeps raw unpinned clip motion (root travels to Z = 1.4).
            let model = trail(
                world,
                &json!({ "entity": e.to_bits(), "bones": ["root"], "space": "model" }),
            )
            .expect("model trail");
            let last_model = model["bones"][0]["points"]
                .as_array()
                .expect("points")
                .last()
                .expect("frame 30");
            let mpos = last_model["position"].as_array().expect("position");
            let got_model = Vec3::new(
                mpos[0].as_f64().expect("x") as f32,
                mpos[1].as_f64().expect("y") as f32,
                mpos[2].as_f64().expect("z") as f32,
            );
            assert!(
                (got_model - Vec3::new(0.0, 0.1, 1.4)).length() < 1e-5,
                "mode {mode:?}: model space stays unpinned, got {got_model:?}"
            );
        };

        check_mode(RootMotionMode::XZ);
        check_mode(RootMotionMode::XYZ);
        check_mode(RootMotionMode::Yaw);
    }

    /// An omitted `to` uses the clip's real last frame, never
    /// silently clamping to `MAX_TRAIL_FRAMES - 1` or extending `to` to a `from` past the clip end.
    #[test]
    fn omitted_to_refuses_bad_range_on_long_clip_and_past_end_from() {
        let mut app = App::new();
        let world = app.world_mut();
        let skeleton = std::sync::Arc::new(
            regia_animation::Skeleton::from_local_bind(
                vec!["root".into(), "hand".into()],
                vec![None, Some(0)],
                vec![translated(Vec3::ZERO), translated(Vec3::new(0.0, 0.5, 0.0))],
            )
            .expect("valid skeleton"),
        );
        // 400 s at 30 fps = last frame 12_000 (12_001 frames > MAX_TRAIL_FRAMES).
        let mut long_clip = AnimationClip::empty("long", 400.0);
        long_clip.sample_rate = 30.0;
        let long_e = world
            .spawn((
                Animator::single(long_clip, false),
                SkinnedMesh {
                    skeleton: std::sync::Arc::clone(&skeleton),
                    joints: Vec::new(),
                },
                GlobalTransform::IDENTITY,
            ))
            .id();

        let reason = |r: Result<Value, RpcError>| {
            r.err()
                .and_then(|e| e.data)
                .and_then(|d| d.get("reason").cloned())
                .unwrap_or(Value::Null)
        };
        // Default range 0..=12000 exceeds MAX_TRAIL_FRAMES -> bad_range, never silent truncation.
        assert_eq!(
            reason(trail(
                world,
                &json!({ "entity": long_e.to_bits(), "bones": ["hand"] })
            )),
            json!("bad_range")
        );
        // With `from` late enough that `from..=12000` fits in 10_000 frames, omitted `to` reaches 12_000.
        let tail = trail(
            world,
            &json!({ "entity": long_e.to_bits(), "bones": ["hand"], "from": 5000 }),
        )
        .expect("5000..=12000 fits in MAX_TRAIL_FRAMES");
        assert_eq!(tail["from"], json!(5000));
        assert_eq!(tail["to"], json!(12_000));
        assert_eq!(tail["bones"][0]["points"].as_array().map(Vec::len), Some(7001));

        // On a 1 s clip (last frame 30), `from` past the end with omitted `to` refuses bad_range.
        let short_e = rig(world);
        assert_eq!(
            reason(trail(
                world,
                &json!({ "entity": short_e.to_bits(), "bones": ["hand"], "from": 50 })
            )),
            json!("bad_range")
        );
    }

    /// When `space` is `"world"` (or omitted) and the entity has no
    /// `GlobalTransform`, `anim.trail` refuses `bad_setting` instead of labeling model space
    /// `"world"`. Explicit `"model"` still succeeds.
    #[test]
    fn world_space_refuses_when_global_transform_is_missing() {
        let mut app = App::new();
        let world = app.world_mut();
        let skeleton = std::sync::Arc::new(
            regia_animation::Skeleton::from_local_bind(
                vec!["root".into(), "hand".into()],
                vec![None, Some(0)],
                vec![translated(Vec3::ZERO), translated(Vec3::new(0.0, 0.5, 0.0))],
            )
            .expect("valid skeleton"),
        );
        let mut clip = AnimationClip::empty("wave", 1.0);
        clip.sample_rate = 30.0;
        let e = world
            .spawn((
                Animator::single(clip, true),
                SkinnedMesh {
                    skeleton,
                    joints: Vec::new(),
                },
            ))
            .id();

        let reason = |r: Result<Value, RpcError>| {
            r.err()
                .and_then(|e| e.data)
                .and_then(|d| d.get("reason").cloned())
                .unwrap_or(Value::Null)
        };
        assert_eq!(
            reason(trail(world, &json!({ "entity": e.to_bits(), "bones": ["hand"] }))),
            json!("bad_setting")
        );
        assert_eq!(
            reason(trail(
                world,
                &json!({ "entity": e.to_bits(), "bones": ["hand"], "space": "world" })
            )),
            json!("bad_setting")
        );
        let model = trail(
            world,
            &json!({ "entity": e.to_bits(), "bones": ["hand"], "space": "model" }),
        )
        .expect("model space needs no GlobalTransform");
        assert_eq!(model["space"], json!("model"));
        assert_eq!(model["bones"][0]["points"].as_array().map(Vec::len), Some(31));
    }
}
