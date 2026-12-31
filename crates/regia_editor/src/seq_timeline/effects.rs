// SPDX-License-Identifier: MPL-2.0
//! Editor deterministic effect-track evaluation and `editor.seq_effect_state` (ADR-14895).
//!
//! Runs the same [`SequenceEffects`] deterministic evaluator as runtime playback and render-out,
//! resolving `.vfx.ron` assets from the edit world's [`VfxScene`], project files under
//! `project_root`, or built-in showcase definitions.

use std::collections::BTreeMap;

use regia_agent::protocol::RpcError;
use regia_core::math::Vec3;
use regia_ecs::prelude::*;
use regia_framework::sequencer::edit::EditError;
use regia_framework::sequencer::{
    Channel, EffectEvalParams, EffectSectionStatus, EffectStopMode, MAX_RESIM_STEPS, SequenceBindings,
    SequenceEffects, SequenceLibrary, SequencePlayer, resolve_vfx_def,
};
use regia_scene::prelude::{GlobalTransform, Transform};
use regia_vfx::format::VfxSystemDef;
use regia_vfx::scene::{VfxLibrary, VfxScene};
use serde_json::{Value, json};

use crate::seq_curve_panel::{SeqCurvePanel, player_of, project_root};

fn effect_error(code: &'static str, message: impl Into<String>) -> RpcError {
    super::rpc(EditError {
        code,
        message: message.into(),
    })
}

/// Resolves a `.vfx.ron` definition from `VfxScene`, the project directory, or built-in showcase
/// effects.
pub(crate) fn load_effect_def(world: &World, name: &str) -> Option<VfxSystemDef> {
    if let Some(scene) = world.get_resource::<VfxScene>()
        && let Some(def) = resolve_vfx_def(scene.library(), name)
    {
        return Some(def.clone());
    }
    if let Some(root) = project_root(world) {
        let candidate = root.join(name);
        if candidate.is_file()
            && let Ok(text) = std::fs::read_to_string(&candidate)
            && let Ok(def) = VfxSystemDef::from_ron(&text)
        {
            return Some(def);
        }
    }
    // Fall back to built-in showcase effects by name or file stem so editor previews and tests
    // can reference standard effects without requiring a full project library load.
    let mut lib = VfxLibrary::new();
    for def in regia_vfx::showcase_effects() {
        let _ = lib.add(def);
    }
    resolve_vfx_def(&lib, name).cloned()
}

/// Evaluates all active effect sections of `player` at `time` (seconds) through
/// [`SequenceEffects`] in `world` and returns their deterministic statuses.
pub fn evaluate_player_effects(
    world: &mut World,
    player: Entity,
    time: f64,
    uncapped: bool,
    stop_mode: EffectStopMode,
) -> Vec<EffectSectionStatus> {
    let Some(p) = world.get::<SequencePlayer>(player) else {
        return Vec::new();
    };
    let sequence = p.sequence().clone();
    let fps = sequence.fps;
    let bindings = world.get::<SequenceBindings>(player).cloned();
    let library = world.get_resource::<SequenceLibrary>().cloned();

    // Pre-collect poses for bound entities so we hold no conflicting world borrows.
    let mut poses: BTreeMap<String, (Vec3, Vec3)> = BTreeMap::new();
    if let Some(table) = &bindings {
        for (name, _) in table.iter() {
            if let Some(e) = crate::seq_tracks::resolve_binding(world, player, name) {
                let pose = if let Some(g) = world.get::<GlobalTransform>(e) {
                    let (_, rot, pos) = g.0.to_scale_rotation_translation();
                    (pos, rot * Vec3::Z)
                } else if let Some(tf) = world.get::<Transform>(e) {
                    (tf.translation, tf.rotation * Vec3::Z)
                } else {
                    (Vec3::ZERO, Vec3::Z)
                };
                poses.insert(name.to_string(), pose);
            }
        }
    }

    // Pre-collect definitions for every effect section referenced at `time`.
    let frame = match library.as_ref() {
        Some(lib) => sequence.sample_with(time, lib),
        None => sequence.sample(time),
    };
    let mut defs: BTreeMap<String, VfxSystemDef> = BTreeMap::new();
    for s in &frame.effects {
        if !defs.contains_key(s.effect)
            && let Some(def) = load_effect_def(world, s.effect)
        {
            defs.insert(s.effect.to_string(), def);
        }
    }

    let mut effects = world.remove_resource::<SequenceEffects>().unwrap_or_default();
    let mut scene = world.remove_resource::<VfxScene>();
    let eval_params = EffectEvalParams {
        player,
        sequence: &sequence,
        library: library.as_ref(),
        time,
        rate: fps,
        uncapped,
        stop_mode,
    };
    let statuses = effects.evaluate(
        &eval_params,
        |name| defs.get(name).cloned(),
        |target| {
            target
                .and_then(|t| poses.get(t).copied())
                .unwrap_or((Vec3::ZERO, Vec3::Z))
        },
        scene.as_mut(),
    );
    if let Some(sc) = scene {
        world.insert_resource(sc);
    }
    world.insert_resource(effects);
    statuses
}

/// Returns whether any tracked effect section on `player` is currently flagged as hitting the
/// [`MAX_RESIM_STEPS`] cap (used by timeline rendering to draw the cap marker).
pub(super) fn capped_sections(world: &World, player: Entity) -> BTreeMap<(usize, usize), bool> {
    let mut out = BTreeMap::new();
    let Some(effects) = world.get_resource::<SequenceEffects>() else {
        return out;
    };
    for st in effects.sections(player) {
        if st.path.len() == 2 {
            out.insert((st.path[0], st.path[1]), st.capped);
        }
    }
    out
}

fn status_json(st: &EffectSectionStatus) -> Value {
    let section = if st.path.len() >= 2 {
        st.path[st.path.len() - 1]
    } else {
        0
    };
    json!({
        "path": st.path,
        "track": st.track,
        "section": section,
        "target": st.target,
        "effect": st.effect,
        "active": st.active,
        "sim_time": st.sim_time,
        "age": st.age,
        "step": st.step,
        "seed": st.seed,
        "live_particles": st.live_particles,
        "capped": st.capped,
        "cap_steps": MAX_RESIM_STEPS,
        "state_hash": format!("{:016x}", st.state_hash),
        "resims": st.resims,
        "stop_mode": st.stop_mode.name(),
        "error": st.error,
    })
}

/// `editor.seq_effect_state`: deterministically evaluates active effect sections at `time` (or
/// the player's current playhead) and returns live particle count, age, step, seed, cap flag and
/// particle state hash.
pub(super) fn seq_effect_state(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut panel = SeqCurvePanel {
        player: world.get_resource::<SeqCurvePanel>().and_then(|p| p.player),
        ..SeqCurvePanel::default()
    };
    if let Some(id) = params.get("player").and_then(Value::as_u64) {
        panel.player = Some(Entity::from_bits(id));
    }
    let Some(entity) = player_of(world, &panel) else {
        return Err(effect_error("seq_curve_no_player", "no sequence player exists"));
    };
    let (sequence, default_time) = {
        let Some(p) = world.get::<SequencePlayer>(entity) else {
            return Err(effect_error("seq_curve_no_player", "no sequence player exists"));
        };
        (p.sequence().clone(), p.time())
    };
    let time = match params.get("time") {
        None | Some(Value::Null) => default_time,
        Some(v) => {
            let t = v
                .as_f64()
                .ok_or_else(|| RpcError::invalid_params("`time` must be a number"))?;
            if !t.is_finite() || t < 0.0 {
                return Err(effect_error(
                    "seq_effect_bad_time",
                    format!("time {t} must be finite and zero or more"),
                ));
            }
            t
        }
    };
    let uncapped = params.get("uncapped").and_then(Value::as_bool).unwrap_or(false);
    let stop_mode = match params.get("stop_mode") {
        None | Some(Value::Null) => EffectStopMode::ClearImmediately,
        Some(Value::String(s)) => EffectStopMode::parse(s).ok_or_else(|| {
            effect_error(
                "seq_effect_bad_stop_mode",
                format!("unknown stop_mode `{s}` (clear, stop_spawning)"),
            )
        })?,
        Some(_) => {
            return Err(RpcError::invalid_params("`stop_mode` must be a string"));
        }
    };
    let filter_track = if let Some(val) = params.get("track") {
        let idx = if let Some(name) = val.as_str() {
            sequence
                .tracks
                .iter()
                .position(|t| t.name == name)
                .ok_or_else(|| effect_error("seq_effect_bad_track", format!("no track named `{name}`")))?
        } else if let Some(i) = val.as_u64().and_then(|n| usize::try_from(n).ok()) {
            if i >= sequence.tracks.len() {
                return Err(effect_error(
                    "seq_effect_bad_track",
                    format!("track index {i} out of range"),
                ));
            }
            i
        } else {
            return Err(RpcError::invalid_params("`track` must be a track name or index"));
        };
        if !matches!(sequence.tracks[idx].keys, Channel::Effect(_)) {
            return Err(effect_error(
                "seq_effect_not_effect",
                format!("track `{}` is not an effect track", sequence.tracks[idx].name),
            ));
        }
        Some(sequence.tracks[idx].name.clone())
    } else {
        None
    };
    let filter_section = params
        .get("section")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok());

    let statuses = evaluate_player_effects(world, entity, time, uncapped, stop_mode);
    let filtered: Vec<Value> = statuses
        .iter()
        .filter(|st| {
            filter_track.as_deref().is_none_or(|t| st.track == t)
                && filter_section.is_none_or(|sec| st.path.last().copied() == Some(sec))
        })
        .map(status_json)
        .collect();

    Ok(json!({
        "player": entity.to_bits(),
        "time": time,
        "fps": sequence.fps,
        "uncapped": uncapped,
        "stop_mode": stop_mode.name(),
        "effects": filtered,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_core::id::Guid;
    use regia_framework::sequencer::{Binding, EffectSection, Sequence, Track};
    use regia_scene::prelude::EntityGuid;

    /// The particle state of a `sparks` section at 0.5 s, its target bound as `bind` says to an
    /// entity away from the origin.
    fn state_with(bind: impl Fn(Entity, Guid) -> Option<Binding>) -> u64 {
        let mut world = World::new();
        let guid = Guid::from_u128(77);
        let hero = world
            .spawn((
                EntityGuid(guid),
                GlobalTransform::IDENTITY
                    .mul_transform(&Transform::from_translation(Vec3::new(10.0, 2.0, -5.0))),
            ))
            .id();
        let sequence = Sequence {
            fps: 30.0,
            tracks: vec![Track {
                name: "fx".into(),
                target: "hero".into(),
                property: String::new(),
                keys: Channel::Effect(vec![EffectSection::new("sparks", 0.0, 2.0)]),
                enabled: true,
                locked: false,
                folder: None,
                pre_extrap: Default::default(),
                post_extrap: Default::default(),
            }],
            ..Sequence::default()
        };
        let mut table = SequenceBindings::default();
        if let Some(binding) = bind(hero, guid) {
            table.bind("hero", binding);
        }
        let player = world.spawn((SequencePlayer::new(sequence), table)).id();
        let states =
            evaluate_player_effects(&mut world, player, 0.5, false, EffectStopMode::ClearImmediately);
        assert_eq!(states.len(), 1);
        assert_eq!(states[0].error, None);
        assert!(states[0].live_particles > 0);
        states[0].state_hash
    }

    /// An effect plays at its target whether the binding names the entity or its guid.
    #[test]
    fn a_guid_binding_places_the_effect_like_an_entity_binding() {
        let by_entity = state_with(|e, _| Some(Binding::Entity(e)));
        let unbound = state_with(|_, _| None);
        assert_ne!(by_entity, unbound, "the pose reaches the effect");
        assert_eq!(state_with(|_, guid| Some(Binding::Guid(guid))), by_entity);
        assert_eq!(
            state_with(|_, _| Some(Binding::Guid(Guid::from_u128(5)))),
            unbound,
            "a guid no entity has is no pose"
        );
    }
}
