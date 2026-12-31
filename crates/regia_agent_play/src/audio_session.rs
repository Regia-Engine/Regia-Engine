// SPDX-License-Identifier: MPL-2.0
//! `audio.session` and `audio.simulate_interruption` (spec 140 § 6.4 and § 10, IOS-14,
//! ADR-10925): the audio session's category and interruption state, and a test hook that queues
//! an interruption the way the iOS observer does. Guide: `book/agents/audio-session.md`.

use regia_app::prelude::*;
use regia_audio::{AudioInterruption, AudioSession};
use serde_json::{Value, json};

use crate::protocol::RpcError;

/// `audio.simulate_interruption` without an audio session (no `AudioPlugin`).
pub(crate) const AUDIO_SESSION_MISSING: &str = "audio_session_missing";

fn session_json(world: &World) -> Value {
    let Some(session) = world.get_resource::<AudioSession>() else {
        return json!({ "available": false });
    };
    let output_suspended = world
        .get_resource::<regia_audio::Audio>()
        .map(regia_audio::Audio::output_suspended);
    json!({
        "available": true,
        "platform": std::env::consts::OS,
        "category": session.category().as_str(),
        "category_applied": session.category_applied(),
        "active": session.active(),
        "interrupted": session.interrupted(),
        "interruption_count": session.interruption_count(),
        "restart_pending": session.restart_pending(),
        "restarts": session.restarts(),
        "pending_interruptions": session.pending_interruptions(),
        "last_route": session.last_route(),
        "last_error": session.last_error(),
        "output_suspended": output_suspended,
    })
}

/// `audio.session`: the configured category, whether iOS applied it, the interruption state
/// and count, and the last output route.
#[doc(hidden)]
pub fn session(world: &mut World) -> Result<Value, RpcError> {
    Ok(session_json(world))
}

/// `audio.simulate_interruption`: queues `began` or `ended` (with `should_resume`) for the next
/// frame's session update, exactly as the iOS observer would; returns the session before it
/// applies (read `audio.session` after a frame).
#[doc(hidden)]
pub fn simulate_interruption(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let phase = crate::params::opt_str(params, "phase")?
        .ok_or_else(|| RpcError::invalid_params("`phase` (began | ended) is required"))?;
    let should_resume = crate::params::opt_bool(params, "should_resume")?.unwrap_or(true);
    let event = match phase {
        "began" => AudioInterruption::Began,
        "ended" => AudioInterruption::Ended { should_resume },
        other => {
            return Err(RpcError::invalid_params(format!(
                "unknown phase {other:?}: began | ended"
            )));
        }
    };
    match world.get_resource_mut::<AudioSession>() {
        Some(mut session) => session.push_interruption(event),
        None => {
            return Err(RpcError::new(
                crate::protocol::UNSUPPORTED,
                AUDIO_SESSION_MISSING,
                "this app has no audio session (no AudioPlugin)",
                "add regia_audio::AudioPlugin; headless servers have no audio",
            ));
        }
    }
    Ok(json!({ "queued": phase, "session": session_json(world) }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app() -> App {
        let mut app = App::new();
        app.insert_resource(regia_audio::AudioSettings {
            headless: true,
            ..Default::default()
        });
        app.add_plugins(regia_audio::AudioPlugin);
        app.update();
        app
    }

    /// IOS-14 through the agent: the default category is reported, a simulated interruption
    /// pauses the output and counts, and its end restarts it.
    #[test]
    fn a_simulated_interruption_pauses_and_restarts_the_output() {
        let mut app = app();
        let s = session(app.world_mut()).expect("session");
        assert_eq!(s["available"], true);
        assert_eq!(s["category"], "ambient");
        assert_eq!(s["interrupted"], false);
        assert_eq!(s["output_suspended"], false);

        let queued = simulate_interruption(app.world_mut(), &json!({ "phase": "began" })).expect("began");
        assert_eq!(queued["queued"], "began");
        assert_eq!(queued["session"]["pending_interruptions"], 1);
        app.update();
        let s = session(app.world_mut()).expect("session");
        assert_eq!(
            (s["interrupted"].clone(), s["interruption_count"].clone()),
            (json!(true), json!(1))
        );
        assert_eq!(s["output_suspended"], true);

        simulate_interruption(
            app.world_mut(),
            &json!({ "phase": "ended", "should_resume": false }),
        )
        .expect("ended");
        app.update();
        let s = session(app.world_mut()).expect("session");
        assert_eq!(s["interrupted"], false);
        assert_eq!(s["active"], true);
        assert_eq!(s["restarts"], 1);
        assert_eq!(s["output_suspended"], false);
    }

    #[test]
    fn bad_phases_and_a_missing_session_are_refused() {
        let mut app = app();
        for bad in [json!({}), json!({ "phase": "paused" }), json!({ "phase": 3 })] {
            let err = simulate_interruption(app.world_mut(), &bad).expect_err("refused");
            assert_eq!(err.code, crate::protocol::INVALID_PARAMS, "{bad}");
        }
        let mut bare = World::new();
        assert_eq!(session(&mut bare).expect("read")["available"], false);
        let err = simulate_interruption(&mut bare, &json!({ "phase": "began" })).expect_err("no session");
        assert_eq!(err.data.expect("data")["code"], AUDIO_SESSION_MISSING);
    }
}
