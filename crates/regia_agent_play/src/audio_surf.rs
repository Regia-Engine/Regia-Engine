// SPDX-License-Identifier: MPL-2.0
//! `audio.surf_enable`, `audio.surf_levels` and `audio.surf_voices`
//! (`book/agents/audio-surf.md`, ADR-16501).
//!
//! The session is its own resource. These methods do not require the audio
//! device. `enable` creates the session when it is missing. `levels` and
//! `voices` read the last rendered block and do not synthesize one.

use regia_audio::StealPolicy;
use regia_audio::surf::SurfEngine;
use regia_ecs::prelude::*;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError};

/// Offline surf renderer owned by the agent world.
#[derive(Resource)]
pub struct SurfSession {
    /// The renderer. Push shore and bore events here, then `publish`, then
    /// `render_block` from the audio callback.
    pub engine: SurfEngine,
}

const DEFAULT_RATE: f64 = 48_000.0;
const DEFAULT_SEED: u32 = 1;
const DEFAULT_CAP: u32 = 32;
const GAIN_MAX: f64 = 4.0;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnableParams {
    #[serde(default = "default_enabled")]
    enabled: bool,
    #[serde(default = "default_gain")]
    gain: f64,
    #[serde(default = "default_cap")]
    voice_limit: u32,
    #[serde(default = "default_steal")]
    steal: String,
}

fn default_enabled() -> bool {
    true
}

fn default_gain() -> f64 {
    1.0
}

fn default_cap() -> u32 {
    DEFAULT_CAP
}

fn default_steal() -> String {
    "oldest".to_string()
}

struct Applied {
    enabled: bool,
    gain: f32,
    voice_limit: u32,
    steal: StealPolicy,
}

fn bad_params(detail: impl std::fmt::Display) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "surf_bad_params",
        format!("bad surf parameters: {detail}"),
        "pass { enabled, gain, voice_limit, steal } with gain in 0..=4, voice_limit in 1..=320, \
         steal one of oldest, quietest, random, none",
    )
}

fn unavailable() -> RpcError {
    RpcError::new(
        NOT_FOUND,
        "surf_unavailable",
        "no surf session is in this world",
        "call audio.surf_enable first",
    )
}

fn parse_enable(params: &Value) -> Result<EnableParams, RpcError> {
    match params {
        Value::Null => Ok(EnableParams {
            enabled: default_enabled(),
            gain: default_gain(),
            voice_limit: default_cap(),
            steal: default_steal(),
        }),
        Value::Object(_) => serde_json::from_value(params.clone()).map_err(bad_params),
        _ => Err(bad_params("expected an object")),
    }
}

fn steal_policy(name: &str) -> Result<StealPolicy, RpcError> {
    match name {
        "oldest" => Ok(StealPolicy::Oldest),
        "quietest" => Ok(StealPolicy::Quietest),
        "random" => Ok(StealPolicy::Random),
        "none" => Ok(StealPolicy::None),
        _ => Err(bad_params(
            "steal must be \"oldest\", \"quietest\", \"random\", or \"none\"",
        )),
    }
}

fn applied(params: EnableParams) -> Result<Applied, RpcError> {
    if !params.gain.is_finite() || !(0.0..=GAIN_MAX).contains(&params.gain) {
        return Err(bad_params("gain must be finite and in 0..=4"));
    }
    if !(1..=320).contains(&params.voice_limit) {
        return Err(bad_params("voice_limit must be an integer in 1..=320"));
    }
    Ok(Applied {
        enabled: params.enabled,
        gain: params.gain as f32,
        voice_limit: params.voice_limit,
        steal: steal_policy(&params.steal)?,
    })
}

fn policy_name(policy: StealPolicy) -> &'static str {
    match policy {
        StealPolicy::Oldest => "oldest",
        StealPolicy::Quietest => "quietest",
        StealPolicy::Random => "random",
        StealPolicy::None => "none",
    }
}

fn apply(world: &mut World, applied: &Applied) {
    if world.get_resource::<SurfSession>().is_some() {
        let mut session = world.resource_mut::<SurfSession>();
        session.engine.set_enabled(applied.enabled);
        session.engine.set_gain(applied.gain);
        session.engine.set_voice_cap(applied.voice_limit);
        session.engine.set_steal_policy(applied.steal);
        session.engine.publish();
    } else {
        let mut engine = SurfEngine::new(DEFAULT_RATE, DEFAULT_SEED, applied.voice_limit, applied.steal);
        engine.set_enabled(applied.enabled);
        engine.set_gain(applied.gain);
        engine.publish();
        world.insert_resource(SurfSession { engine });
    }
}

fn applied_json(applied: &Applied) -> Value {
    json!({
        "enabled": applied.enabled,
        "gain": applied.gain,
        "voice_limit": applied.voice_limit,
        "steal": policy_name(applied.steal),
    })
}

fn expect_empty(params: &Value) -> Result<(), RpcError> {
    match params {
        Value::Null => Ok(()),
        Value::Object(map) if map.is_empty() => Ok(()),
        Value::Object(_) => Err(bad_params("this method takes no parameters")),
        _ => Err(bad_params("expected an object")),
    }
}

/// `audio.surf_enable`: create or replace the surf configuration and publish it.
///
/// Omitted fields take the defaults (enabled true, gain 1, voice limit 32, oldest).
/// A null parameter object is those defaults. The session this call creates uses
/// 48 kHz and seed 1. A session already in the world keeps its rate and seed.
#[doc(hidden)]
pub fn enable(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let applied = applied(parse_enable(params)?)?;
    apply(world, &applied);
    Ok(applied_json(&applied))
}

/// `audio.surf_levels`: the last rendered block. Does not render.
#[doc(hidden)]
pub fn levels(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    expect_empty(params)?;
    let Some(session) = world.get_resource::<SurfSession>() else {
        return Err(unavailable());
    };
    let levels = session.engine.levels();
    Ok(json!({
        "enabled": levels.enabled,
        "near": levels.near,
        "far": levels.far,
        "wind": levels.wind,
        "breaking": levels.breaking,
        "foam": levels.foam,
        "swash": levels.swash,
    }))
}

/// `audio.surf_voices`: voice counts from the last rendered block. Does not render.
#[doc(hidden)]
pub fn voices(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    expect_empty(params)?;
    let Some(session) = world.get_resource::<SurfSession>() else {
        return Err(unavailable());
    };
    let stats = session.engine.voice_stats();
    Ok(json!({
        "active": stats.active,
        "cap": stats.cap,
        "stolen": stats.stolen,
        "refused": stats.refused,
        "policy": policy_name(stats.policy),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const METHODS: [&str; 3] = ["audio.surf_enable", "audio.surf_levels", "audio.surf_voices"];

    fn code(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|data| data.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }

    #[test]
    fn enable_defaults_then_levels_and_voices_read_the_session() {
        assert_eq!(METHODS[0], "audio.surf_enable");
        let mut world = World::new();
        let created = enable(&mut world, &Value::Null).expect("defaults");
        assert_eq!(created["enabled"], json!(true));
        assert_eq!(created["gain"], json!(1.0));
        assert_eq!(created["voice_limit"], json!(32));
        assert_eq!(created["steal"], json!("oldest"));
        assert!(world.get_resource::<SurfSession>().is_some());

        let levels = levels(&mut world, &json!({})).expect("levels");
        assert_eq!(levels["enabled"], json!(true));
        assert_eq!(levels["near"], json!(0.0));
        assert_eq!(levels["far"], json!(1.0));

        let voices = voices(&mut world, &json!({})).expect("voices");
        assert_eq!(voices["active"], json!(0));
        assert_eq!(voices["cap"], json!(32));
        assert_eq!(voices["stolen"], json!(0));
        assert_eq!(voices["refused"], json!(0));
        assert_eq!(voices["policy"], json!("oldest"));
    }

    #[test]
    fn enable_applies_a_full_configuration() {
        let mut world = World::new();
        let applied = enable(
            &mut world,
            &json!({"enabled": false, "gain": 0.5, "voice_limit": 8, "steal": "none"}),
        )
        .expect("enable");
        assert_eq!(applied["enabled"], json!(false));
        assert_eq!(applied["voice_limit"], json!(8));
        assert_eq!(applied["steal"], json!("none"));
        let voices = voices(&mut world, &Value::Null).expect("voices");
        assert_eq!(voices["cap"], json!(8));
        assert_eq!(voices["policy"], json!("none"));
    }

    #[test]
    fn bad_params_name_surf_bad_params_and_carry_a_hint() {
        let mut world = World::new();
        for bad in [
            json!({"gain": 5.0}),
            json!({"gain": -0.1}),
            json!({"voice_limit": 0}),
            json!({"voice_limit": 321}),
            json!({"steal": "loudest"}),
            json!({"gain": "loud"}),
            json!({"x": 1}),
            json!([]),
        ] {
            let err = enable(&mut world, &bad).expect_err("must reject");
            assert_eq!(code(&err), "surf_bad_params");
            assert!(err.data.as_ref().and_then(|d| d.get("hint")).is_some());
            assert_eq!(err.code, INVALID_PARAMS);
        }
        assert!(world.get_resource::<SurfSession>().is_none());
        let err = levels(&mut world, &json!({"x": true})).expect_err("stray");
        assert_eq!(code(&err), "surf_bad_params");
    }

    #[test]
    fn a_later_enable_replaces_the_whole_configuration() {
        let mut world = World::new();
        enable(
            &mut world,
            &json!({"enabled": false, "gain": 0.25, "voice_limit": 4, "steal": "quietest"}),
        )
        .expect("first");
        let applied = enable(&mut world, &json!({})).expect("defaults again");
        assert_eq!(applied["enabled"], json!(true));
        assert_eq!(applied["gain"], json!(1.0));
        assert_eq!(applied["voice_limit"], json!(32));
        assert_eq!(applied["steal"], json!("oldest"));
        // Voice counts stay on the last render. This call publishes and does not render.
        let voices = voices(&mut world, &json!({})).expect("voices");
        assert_eq!(voices["cap"], json!(4));
        assert_eq!(voices["policy"], json!("quietest"));
        assert_eq!(voices["active"], json!(0));
    }

    #[test]
    fn levels_and_voices_without_a_session_are_surf_unavailable() {
        assert_eq!(METHODS[1], "audio.surf_levels");
        assert_eq!(METHODS[2], "audio.surf_voices");
        let mut world = World::new();
        let err = levels(&mut world, &json!({})).expect_err("no session");
        assert_eq!(code(&err), "surf_unavailable");
        assert_eq!(err.code, NOT_FOUND);
        assert!(err.data.as_ref().and_then(|d| d.get("hint")).is_some());
        let err = voices(&mut world, &Value::Null).expect_err("no session");
        assert_eq!(code(&err), "surf_unavailable");
    }
}
