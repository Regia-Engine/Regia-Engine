// SPDX-License-Identifier: MPL-2.0
//! Runtime agent-protocol surface for animation dynamics layers (ADR-14316,
//! `book/agents/anim-dynamics-layer.md`):
//!
//! - `anim.dynamics_list`: inspect dynamics layers attached to a rig entity.
//! - `anim.dynamics_set_enabled`: enable or disable a dynamics layer (disabling drops its physics world).
//! - `anim.dynamics_bake`: deterministically bake a rig's dynamics layers over a frame range in
//!   `Mode::Strict` and return the baked clip metrics and canonical key hash.

use regia_animation::dynamics_layer::{
    AnimLayer, AnimLayerKind, AnimLayerStack, BakeOptions, DynamicsLayerError, DynamicsLayers, FlattenMode,
    LayerBlendMode, clip_canonical_key_bytes,
};
use regia_animation::{AnimationClip, Animator, AnimatorSource, SkinnedMesh};
use regia_app::prelude::*;
use serde_json::{Value, json};

use crate::protocol::RpcError;

/// Error reason codes returned in `data.reason` by `anim.dynamics_*` methods.
pub const DYNAMICS_AGENT_ERROR_CODES: [&str; 12] = [
    "no_skeleton",
    "no_dynamics",
    "unknown_layer",
    "unknown_body",
    "unknown_joint",
    "unknown_wind",
    "unknown_articulation",
    "bad_setting",
    "bad_chain",
    "bad_range",
    "unknown_clip",
    "clip_required",
];

fn refused(reason: &str, message: impl Into<String>) -> RpcError {
    let mut error = RpcError::invalid_params(message);
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("reason".into(), json!(reason));
        data.insert("hint".into(), json!("see book/agents/anim-dynamics-layer.md"));
    }
    error
}

fn map_dyn_err(e: DynamicsLayerError) -> RpcError {
    refused(e.code, e.message)
}

fn blend_mode_str(mode: LayerBlendMode) -> &'static str {
    match mode {
        LayerBlendMode::Blend => "blend",
        LayerBlendMode::Additive => "additive",
        LayerBlendMode::Subtractive => "subtractive",
    }
}

fn layer_summary(index: usize, layer: &AnimLayer) -> Value {
    match &layer.kind {
        AnimLayerKind::Dynamics(dyn_layer) => {
            let ws = dyn_layer.world_state();
            let s = &dyn_layer.spec.settings;
            json!({
                "index": index,
                "name": layer.name,
                "kind": "dynamics",
                "enabled": layer.enabled,
                "weight": layer.weight,
                "blend_mode": blend_mode_str(layer.blend_mode),
                "has_world": dyn_layer.has_world(),
                "step_count": ws.map_or(0, |w| w.step_count()),
                "world_bodies": ws.map_or(0, |w| w.body_count()),
                "world_joints": ws.map_or(0, |w| w.joint_count()),
                "settings": {
                    "gravity_enabled": s.gravity_enabled,
                    "gravity": s.gravity,
                    "substeps": s.substeps,
                    "scale": s.scale,
                    "step_hz": s.step_hz,
                    "show_gizmos": s.show_gizmos,
                    "seed": s.seed,
                },
                "bodies": dyn_layer.spec.bodies.len(),
                "articulations": dyn_layer.spec.articulations.len(),
                "winds": dyn_layer.spec.winds.len(),
                "joints": dyn_layer.spec.joints.len(),
            })
        }
        AnimLayerKind::Keyframe(kf) => json!({
            "index": index,
            "name": layer.name,
            "kind": "keyframe",
            "enabled": layer.enabled,
            "weight": layer.weight,
            "blend_mode": blend_mode_str(layer.blend_mode),
            "clip": kf.clip.name,
            "tracks": kf.clip.tracks.len(),
        }),
    }
}

/// `anim.dynamics_list { entity }`.
pub fn list(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = crate::scene::entity_from(params)?;
    if world.get_entity(entity).is_err() {
        return Err(RpcError::not_found(
            format!("entity {} does not exist", entity.to_bits()),
            "list animated rigs with anim.list",
        ));
    }
    let Some(dynamics) = world.get::<DynamicsLayers>(entity) else {
        return Ok(json!({
            "entity": entity.to_bits(),
            "count": 0,
            "layers": [],
        }));
    };
    let rows: Vec<Value> = dynamics
        .layers
        .iter()
        .enumerate()
        .map(|(i, l)| layer_summary(i, l))
        .collect();
    Ok(json!({
        "entity": entity.to_bits(),
        "count": rows.len(),
        "layers": rows,
    }))
}

/// `anim.dynamics_set_enabled { entity, layer, enabled }`.
pub fn set_enabled(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = crate::scene::entity_from(params)?;
    if world.get_entity(entity).is_err() {
        return Err(RpcError::not_found(
            format!("entity {} does not exist", entity.to_bits()),
            "list animated rigs with anim.list",
        ));
    }
    let enabled = params
        .get("enabled")
        .and_then(Value::as_bool)
        .ok_or_else(|| refused("bad_setting", "`enabled` (boolean) is required"))?;

    let Some(mut dynamics) = world.get_mut::<DynamicsLayers>(entity) else {
        return Err(refused(
            "no_dynamics",
            format!("entity {} has no DynamicsLayers component", entity.to_bits()),
        ));
    };

    let idx = resolve_layer_index(&dynamics.layers, params)?;
    dynamics.set_enabled(idx, enabled).map_err(map_dyn_err)?;
    let summary = layer_summary(idx, &dynamics.layers[idx]);
    Ok(json!({
        "entity": entity.to_bits(),
        "layer": summary,
    }))
}

/// `anim.dynamics_bake { entity, from?, to?, clip?, mode?, interval?, offset?, fps? }`.
pub fn bake(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = crate::scene::entity_from(params)?;
    if world.get_entity(entity).is_err() {
        return Err(RpcError::not_found(
            format!("entity {} does not exist", entity.to_bits()),
            "list animated rigs with anim.list",
        ));
    }
    let Some(skeleton) = world
        .get::<SkinnedMesh>(entity)
        .map(|m| std::sync::Arc::clone(&m.skeleton))
    else {
        return Err(refused(
            "no_skeleton",
            format!("entity {} has no SkinnedMesh skeleton", entity.to_bits()),
        ));
    };
    let Some(dynamics) = world.get::<DynamicsLayers>(entity).cloned() else {
        return Err(refused(
            "no_dynamics",
            format!("entity {} has no DynamicsLayers component", entity.to_bits()),
        ));
    };
    if dynamics.layers.is_empty() {
        return Err(refused(
            "unknown_layer",
            format!("entity {} has no layers in DynamicsLayers", entity.to_bits()),
        ));
    }

    let base_clip = resolve_base_clip(world, entity, params)?;
    let fps = match params.get("fps") {
        None | Some(Value::Null) => {
            if base_clip.sample_rate.is_finite() && base_clip.sample_rate > 0.0 {
                base_clip.sample_rate
            } else {
                60.0
            }
        }
        Some(v) => v
            .as_f64()
            .map(|f| f as f32)
            .filter(|f| f.is_finite() && *f > 0.0 && *f <= 480.0)
            .ok_or_else(|| refused("bad_setting", "`fps` must be in (0, 480]"))?,
    };
    let start_frame = opt_u32(params, "from")?.unwrap_or(0);
    let end_frame = match opt_u32(params, "to")? {
        Some(t) => t,
        None => {
            let last = (f64::from(base_clip.duration.max(0.0)) * f64::from(fps)).round();
            if last.is_finite() && last >= f64::from(start_frame) && last <= f64::from(u32::MAX) {
                last as u32
            } else {
                start_frame.saturating_add(60)
            }
        }
    };
    let mode = parse_flatten_mode(params)?;

    let mut stack = AnimLayerStack::new();
    stack.push(AnimLayer::keyframe("base", base_clip.clone()));
    for layer in dynamics.layers {
        stack.push(layer);
    }

    let options = BakeOptions {
        start_frame,
        end_frame,
        clip_fps: fps,
        mode,
        clip_name: format!("{}_baked", base_clip.name),
    };
    let result = stack.bake_stack(&skeleton, &options).map_err(map_dyn_err)?;
    let bytes = clip_canonical_key_bytes(&result.clip);

    Ok(json!({
        "entity": entity.to_bits(),
        "clip": result.clip.name,
        "from": start_frame,
        "to": end_frame,
        "fps": fps,
        "key_frame_count": result.key_frame_count,
        "simulated_steps": result.simulated_steps,
        "track_count": result.clip.tracks.len(),
        "canonical_key_bytes": bytes.len(),
        "canonical_key_hash": format!("0x{:016x}", result.canonical_key_hash),
    }))
}

fn resolve_layer_index(layers: &[AnimLayer], params: &Value) -> Result<usize, RpcError> {
    let Some(val) = params.get("layer") else {
        return Err(refused(
            "unknown_layer",
            "`layer` (index integer or layer name string) is required",
        ));
    };
    if let Some(idx) = val.as_u64() {
        let idx = idx as usize;
        if idx < layers.len() {
            return Ok(idx);
        }
        return Err(refused(
            "unknown_layer",
            format!("layer index {idx} out of range (0..{})", layers.len()),
        ));
    }
    if let Some(name) = val.as_str() {
        return layers
            .iter()
            .position(|l| l.name == name)
            .ok_or_else(|| refused("unknown_layer", format!("no dynamics layer named {name:?}")));
    }
    Err(refused(
        "unknown_layer",
        "`layer` must be an integer index or layer name string",
    ))
}

fn resolve_base_clip(world: &World, entity: Entity, params: &Value) -> Result<AnimationClip, RpcError> {
    let clip_name = crate::params::opt_str(params, "clip")?;
    let Some(animator) = world.get::<Animator>(entity) else {
        return Ok(AnimationClip::empty("bind_pose", 1.0));
    };
    match (&animator.source, clip_name) {
        (AnimatorSource::SingleClip { clip, .. }, None) => Ok((**clip).clone()),
        (AnimatorSource::SingleClip { clip, .. }, Some(name)) if clip.name == name => Ok((**clip).clone()),
        (AnimatorSource::SingleClip { .. }, Some(name)) => Err(refused(
            "unknown_clip",
            format!("the animator plays one clip, not {name:?}"),
        )),
        (AnimatorSource::Graph { clips, .. }, Some(name)) => clips
            .get(name)
            .map(|c| (**c).clone())
            .ok_or_else(|| refused("unknown_clip", format!("the animator has no clip {name:?}"))),
        (AnimatorSource::Graph { clips, .. }, None) => {
            let mut names: Vec<&str> = clips.names().collect();
            names.sort_unstable();
            if names.len() == 1 {
                clips
                    .get(names[0])
                    .map(|c| (**c).clone())
                    .ok_or_else(|| refused("unknown_clip", "the graph's clip is missing"))
            } else if names.is_empty() {
                Ok(AnimationClip::empty("bind_pose", 1.0))
            } else {
                Err(refused(
                    "clip_required",
                    format!(
                        "the animator runs a graph over {} clips: name one with `clip` ({})",
                        names.len(),
                        names.join(", ")
                    ),
                ))
            }
        }
    }
}

fn opt_u32(params: &Value, key: &str) -> Result<Option<u32>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| refused("bad_range", format!("`{key}` must be a frame number >= 0"))),
    }
}

fn parse_flatten_mode(params: &Value) -> Result<FlattenMode, RpcError> {
    let mode_str = crate::params::opt_str(params, "mode")?.unwrap_or("all_frames");
    match mode_str {
        "all_frames" => {
            let interval = opt_u32(params, "interval")?.unwrap_or(1);
            let offset = opt_u32(params, "offset")?.unwrap_or(0);
            if interval == 0 {
                return Err(refused("bad_setting", "`interval` must be >= 1"));
            }
            Ok(FlattenMode::AllFrames { interval, offset })
        }
        "on_twos" => {
            let offset = opt_u32(params, "offset")?.unwrap_or(0);
            Ok(FlattenMode::on_twos(offset))
        }
        "in_keys" | "in_dest_keys" => Ok(FlattenMode::InDestKeys),
        "union_keys" => Ok(FlattenMode::UnionKeys),
        other => Err(refused(
            "bad_setting",
            format!(
                "`mode` must be \"all_frames\", \"on_twos\", \"in_keys\", or \"union_keys\", not {other:?}"
            ),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_animation::dynamics_layer::{DynamicsBodySpec, DynamicsLayerSpec, DynamicsShape};
    use regia_animation::pose::translated;
    use regia_animation::skeleton::{LocalBind, Skeleton};
    use regia_core::math::Vec3;
    use regia_scene::Transform;
    use std::sync::Arc;

    fn rig_world() -> (World, Entity) {
        let mut world = World::new();
        let sk = Arc::new(
            Skeleton::from_local_bind(
                vec!["root".into(), "prop".into()],
                vec![None, Some(0)],
                vec![LocalBind::default(), translated(Vec3::new(0.0, 1.0, 0.0))],
            )
            .expect("skeleton"),
        );
        let binding = regia_animation::components::spawn_skeleton(&mut world, sk);
        let clip = AnimationClip::empty("idle", 0.5);
        let mut spec = DynamicsLayerSpec::default();
        spec.bodies.push(DynamicsBodySpec::dynamic(
            "prop",
            "prop",
            DynamicsShape::Sphere { radius: 0.1 },
        ));
        let mut dynamics = DynamicsLayers::new();
        dynamics.push_dynamics("secondary", spec);
        let entity = world
            .spawn((
                Transform::default(),
                binding,
                Animator::single(clip, true),
                dynamics,
            ))
            .id();
        (world, entity)
    }

    #[test]
    fn dynamics_dispatch_enforces_play_and_accepts_integer_layer_selectors() {
        use crate::dispatch::{LocalReply, call_local};
        let (mut world, entity) = rig_world();
        let mut permissions = crate::AgentPermissions::default();
        permissions.config.permissions = ["read".to_string()].into();
        world.insert_resource(permissions);
        assert!(matches!(
            call_local(
                &mut world,
                "anim.dynamics_list",
                json!({"entity":entity.to_bits()}),
                None
            ),
            LocalReply::Done(Ok(_))
        ));
        let params = json!({"entity":entity.to_bits(), "layer":0, "enabled":false});
        let LocalReply::Done(Err(error)) =
            call_local(&mut world, "anim.dynamics_set_enabled", params.clone(), None)
        else {
            panic!("read-only grants must refuse playback edits")
        };
        assert_eq!(error.code, crate::protocol::PERMISSION_DENIED);
        assert!(world.get::<DynamicsLayers>(entity).expect("layers").layers[0].enabled);
        world
            .resource_mut::<crate::AgentPermissions>()
            .config
            .permissions
            .insert("play".into());
        let LocalReply::Done(Ok(result)) = call_local(&mut world, "anim.dynamics_set_enabled", params, None)
        else {
            panic!("play grant must enable playback edits")
        };
        assert_eq!(result["layer"]["enabled"], false);
        assert!(matches!(
            call_local(
                &mut world,
                "anim.dynamics_bake",
                json!({"entity":entity.to_bits(),"to":2}),
                None
            ),
            LocalReply::Done(Ok(_))
        ));
    }

    #[test]
    fn dynamics_runtime_permissions_and_layer_union_are_declared() {
        let toggle = crate::schema::method("anim.dynamics_set_enabled").expect("toggle schema");
        assert_eq!(toggle.permission, crate::schema::Permission::Play);
        let layer = toggle.params.iter().find(|p| p.name == "layer").expect("layer");
        assert_eq!(layer.kind, "string|integer");
        assert_eq!(
            crate::schema::method("anim.dynamics_bake")
                .expect("bake")
                .permission,
            crate::schema::Permission::Read
        );
    }

    #[test]
    fn omitted_bake_end_does_not_overflow_frame_index() {
        let (mut world, entity) = rig_world();
        let result = bake(&mut world, &json!({"entity": entity.to_bits(), "from": u32::MAX}));
        let result = result.expect("single frame bake");
        assert_eq!(result["to"], u32::MAX);
    }

    #[test]
    fn dynamics_agent_list_toggle_and_deterministic_bake() {
        let (mut world, entity) = rig_world();
        let id = entity.to_bits();

        let listed = list(&mut world, &json!({ "entity": id })).expect("list");
        assert_eq!(listed["count"], 1);
        assert_eq!(listed["layers"][0]["name"], "secondary");
        assert_eq!(listed["layers"][0]["enabled"], true);
        assert_eq!(listed["layers"][0]["has_world"], false);

        // Bake twice and verify identical hash.
        let b1 = bake(
            &mut world,
            &json!({ "entity": id, "from": 0, "to": 30, "fps": 60.0 }),
        )
        .expect("bake 1");
        let b2 = bake(
            &mut world,
            &json!({ "entity": id, "from": 0, "to": 30, "fps": 60.0 }),
        )
        .expect("bake 2");
        assert_eq!(b1["canonical_key_hash"], b2["canonical_key_hash"]);
        assert_eq!(b1["simulated_steps"], 30);

        // Disable layer and verify zero simulated steps.
        let toggled = set_enabled(
            &mut world,
            &json!({ "entity": id, "layer": "secondary", "enabled": false }),
        )
        .expect("disable");
        assert_eq!(toggled["layer"]["enabled"], false);
        assert_eq!(toggled["layer"]["has_world"], false);

        let b_off = bake(
            &mut world,
            &json!({ "entity": id, "from": 0, "to": 30, "fps": 60.0 }),
        )
        .expect("bake disabled");
        assert_eq!(b_off["simulated_steps"], 0);
    }
}
