// SPDX-License-Identifier: MPL-2.0
//! `audio.state` and `audio.set_focus_policy` (`book/agents/audio-focus.md`): inspect and control
//! the audio output gate's focus-loss policy and current output state.

use regia_audio::{Audio, AudioFocusPolicy, AudioFocusState, AudioThrottle};
use regia_ecs::prelude::*;
use regia_framework::settings::GameSettings;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::audio_mix::require_audio;
use crate::protocol::{INVALID_PARAMS, RpcError};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetFocusPolicyParams {
    policy: String,
    db: Option<f64>,
}

fn bad_params(detail: impl std::fmt::Display) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "audio_focus_policy_bad_params",
        format!("bad `audio.set_focus_policy` parameters: {detail}"),
        "pass { policy: \"keep_playing\" | \"suspend\" } or { policy: \"duck\", db: -12.0 } (db in -100..=0)",
    )
}

pub(crate) fn focus_policy_json(policy: AudioFocusPolicy) -> Value {
    match policy {
        AudioFocusPolicy::KeepPlaying => json!({ "mode": "keep_playing" }),
        AudioFocusPolicy::Suspend => json!({ "mode": "suspend" }),
        AudioFocusPolicy::Duck { db } => json!({ "mode": "duck", "db": db }),
    }
}

fn throttle_name(throttle: AudioThrottle) -> &'static str {
    match throttle {
        AudioThrottle::Auto => "auto",
        AudioThrottle::On => "on",
        AudioThrottle::Off => "off",
    }
}

/// `audio.state`: reports the live focus-loss policy, persisted setting, focus-gate state, and
/// output suspension/throttle summary.
#[doc(hidden)]
pub fn state(world: &mut World) -> Result<Value, RpcError> {
    require_audio(world)?;
    let policy = world
        .get_resource::<AudioFocusPolicy>()
        .copied()
        .unwrap_or_default();
    let persisted = world
        .get_resource::<GameSettings>()
        .map(|s| focus_policy_json(s.audio.focus_policy));
    let focus = world
        .get_resource::<AudioFocusState>()
        .copied()
        .unwrap_or_default();
    let throttle = world.get_resource::<AudioThrottle>().copied().unwrap_or_default();
    let audio = world.resource::<Audio>();
    Ok(json!({
        "focus_policy": focus_policy_json(policy),
        "persisted_focus_policy": persisted,
        "focus": {
            "focused": focus.focused(),
            "ever_focused": focus.ever_focused(),
            "holding": focus.holding(),
            "duck_db": audio.focus_duck_db(),
        },
        "output": {
            "suspended": audio.output_suspended(),
            "gate_held": audio.gate_held(),
            "headless": audio.is_headless(),
            "suspend_count": audio.suspend_count(),
            "resume_count": audio.resume_count(),
            "throttle": throttle_name(throttle),
        },
    }))
}

/// `audio.set_focus_policy { policy, db? }`: updates the live [`AudioFocusPolicy`] resource and
/// persists it into `GameSettings.audio.focus_policy` when [`GameSettings`] is present.
#[doc(hidden)]
pub fn set_focus_policy(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let parsed: SetFocusPolicyParams = match params {
        Value::Object(_) => serde_json::from_value(params.clone()).map_err(bad_params)?,
        _ => return Err(bad_params("expected an object with `policy`")),
    };
    require_audio(world)?;
    let next = match parsed.policy.as_str() {
        "keep_playing" => {
            if parsed.db.is_some() {
                return Err(bad_params("`db` is only allowed when `policy` is \"duck\""));
            }
            AudioFocusPolicy::KeepPlaying
        }
        "suspend" => {
            if parsed.db.is_some() {
                return Err(bad_params("`db` is only allowed when `policy` is \"duck\""));
            }
            AudioFocusPolicy::Suspend
        }
        "duck" => {
            let db = parsed
                .db
                .ok_or_else(|| bad_params("`db` is required when `policy` is \"duck\""))?;
            if !db.is_finite() || !(-100.0..=0.0).contains(&db) {
                return Err(bad_params("`db` must be finite and within -100..=0"));
            }
            AudioFocusPolicy::Duck { db: db as f32 }
        }
        other => {
            return Err(bad_params(format!(
                "unknown policy `{other}`; expected \"keep_playing\", \"suspend\", or \"duck\""
            )));
        }
    };
    let before = world
        .get_resource::<AudioFocusPolicy>()
        .copied()
        .unwrap_or_default();
    world.insert_resource(next);
    let persisted = if let Some(mut settings) = world.get_resource_mut::<GameSettings>() {
        settings.audio.focus_policy = next;
        true
    } else {
        false
    };
    Ok(json!({
        "before": focus_policy_json(before),
        "after": focus_policy_json(next),
        "persisted": persisted,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_audio::AudioSettings;

    fn headless_world() -> World {
        let mut world = World::new();
        world.insert_resource(Audio::new(&AudioSettings {
            headless: true,
            ..Default::default()
        }));
        world.insert_resource(AudioFocusPolicy::default());
        world.insert_resource(AudioFocusState::default());
        world.insert_resource(GameSettings::default());
        world
    }

    #[test]
    fn state_and_set_focus_policy_update_live_and_persisted() {
        let mut world = headless_world();
        let initial = state(&mut world).expect("state");
        assert_eq!(initial["focus_policy"], json!({ "mode": "keep_playing" }));
        assert_eq!(initial["output"]["suspended"], json!(false));

        let res = set_focus_policy(&mut world, &json!({ "policy": "suspend" })).expect("set suspend");
        assert_eq!(res["before"], json!({ "mode": "keep_playing" }));
        assert_eq!(res["after"], json!({ "mode": "suspend" }));
        assert_eq!(res["persisted"], json!(true));
        assert_eq!(*world.resource::<AudioFocusPolicy>(), AudioFocusPolicy::Suspend);
        assert_eq!(
            world.resource::<GameSettings>().audio.focus_policy,
            AudioFocusPolicy::Suspend
        );

        let res = set_focus_policy(&mut world, &json!({ "policy": "duck", "db": -12.0 })).expect("set duck");
        assert_eq!(res["after"], json!({ "mode": "duck", "db": -12.0 }));
        let after = state(&mut world).expect("state after duck");
        assert_eq!(after["focus_policy"], json!({ "mode": "duck", "db": -12.0 }));
        assert_eq!(
            after["persisted_focus_policy"],
            json!({ "mode": "duck", "db": -12.0 })
        );
    }

    #[test]
    fn set_focus_policy_rejects_bad_params() {
        let mut world = headless_world();
        for bad in [
            json!({}),
            json!({ "policy": "mute" }),
            json!({ "policy": "duck" }),
            json!({ "policy": "duck", "db": 6.0 }),
            json!({ "policy": "duck", "db": -120.0 }),
            json!({ "policy": "suspend", "db": -6.0 }),
            json!({ "policy": "suspend", "extra": true }),
        ] {
            let err = set_focus_policy(&mut world, &bad).expect_err("must reject");
            assert_eq!(
                err.data.expect("data")["code"],
                json!("audio_focus_policy_bad_params")
            );
        }
    }

    #[test]
    fn missing_audio_returns_unsupported() {
        let mut world = World::new();
        let err = state(&mut world).expect_err("no audio");
        assert_eq!(err.data.expect("data")["code"], json!("F0013"));
        let err = set_focus_policy(&mut world, &json!({ "policy": "suspend" })).expect_err("no audio");
        assert_eq!(err.data.expect("data")["code"], json!("F0013"));
    }
}
