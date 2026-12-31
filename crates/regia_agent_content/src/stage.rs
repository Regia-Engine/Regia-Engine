// SPDX-License-Identifier: MPL-2.0
//! `stage.current` and `stage.request`: the stage a staged app runs and a request for the next
//! one (ADR-11184; `book/agents/stages.md`).

use regia_app::prelude::*;
use regia_app::stage::{
    CurrentStage, MAX_LOADING_FRAMES, PendingStage, RequestStage, StageRunnerStats, validate_stage_name,
};
use serde_json::{Value, json};

use crate::protocol::{self, RpcError};

/// `data.reason` when the app was not started with stages (`regia::run_stages`).
pub(crate) const NO_STAGE_DRIVER: &str = "stage_driver_absent";
/// `data.reason` for an empty, over-long or control-character stage name.
pub(crate) const BAD_STAGE_NAME: &str = "stage_name_invalid";

/// `F0002` with `data.reason`.
fn refused(reason: &str, message: impl Into<String>, hint: &str) -> RpcError {
    let mut error = RpcError::new(protocol::INVALID_PARAMS, "F0002", message, hint);
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("reason".into(), json!(reason));
    }
    error
}

/// `stage.current`: the stage, the changes so far, the pending request, the window facts and
/// the last change's numbers.
#[doc(hidden)]
pub fn current(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let stage = world.get_resource::<CurrentStage>();
    let pending = world.get_resource::<PendingStage>();
    let loading_frames_left = pending.map_or(0, PendingStage::frames_left);
    let pending = pending.and_then(|p| p.next().map(str::to_owned));
    let stats = world.get_resource::<StageRunnerStats>();
    Ok(json!({
        "staged": stage.is_some(),
        "stage": stage.map(|s| s.name.clone()),
        "changes": stage.map_or(0, |s| s.changes),
        "pending": pending,
        "loading_frames_left": loading_frames_left,
        "windows_created": stats.map(|s| s.windows_created),
        "window_id": stats.and_then(|s| s.window_id),
        "last_change": stats.filter(|s| s.changes > 0).map(|s| json!({
            "teardown_ms": s.last_teardown_ms,
            "build_ms": s.last_build_ms,
            "entities_dropped": s.last_entities_dropped,
            "carried": s.last_carried,
        })),
    }))
}

/// `stage.request { stage, loading_frames? }`: writes a [`RequestStage`]; the change runs at the
/// end of the last loading frame (one by default, 0 = this frame).
#[doc(hidden)]
pub fn request(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let name = crate::params::opt_str(params, "stage")?
        .ok_or_else(|| RpcError::invalid_params("`stage` (string) is required"))?;
    let loading_frames = match crate::params::opt_u64(params, "loading_frames")? {
        None => regia_app::stage::DEFAULT_LOADING_FRAMES,
        Some(n) => u32::try_from(n)
            .ok()
            .filter(|n| *n <= MAX_LOADING_FRAMES)
            .ok_or_else(|| {
                RpcError::invalid_params(format!(
                    "`loading_frames` must be an integer 0..={MAX_LOADING_FRAMES}"
                ))
            })?,
    };
    if let Err(err) = validate_stage_name(name) {
        return Err(refused(
            BAD_STAGE_NAME,
            format!("stage {name:?}: {err}"),
            "a stage name is 1-128 bytes with no control characters",
        ));
    }
    let Some(from) = world.get_resource::<CurrentStage>().map(|s| s.name.clone()) else {
        return Err(refused(
            NO_STAGE_DRIVER,
            "this app does not run stages",
            "start the game with regia::run_stages",
        ));
    };
    world.write_message(RequestStage::new(name).with_loading_frames(loading_frames));
    Ok(json!({ "requested": name, "from": from, "loading_frames": loading_frames }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn staged() -> App {
        let mut app = App::new();
        regia_app::stage::install(&mut app, "menu", 0);
        app
    }

    #[test]
    fn a_request_becomes_the_pending_stage() {
        let mut app = staged();
        let reply = request(app.world_mut(), &json!({ "stage": "match" })).expect("ok");
        assert_eq!(reply["from"], "menu");
        app.update();
        let now = current(app.world_mut(), &json!({})).expect("ok");
        assert_eq!(now["stage"], "menu");
        assert_eq!(now["pending"], "match");
        assert_eq!(now["loading_frames_left"], 1);
        assert_eq!(now["staged"], true);
        assert!(
            request(
                app.world_mut(),
                &json!({ "stage": "match", "loading_frames": 601 })
            )
            .is_err()
        );
        let now = request(app.world_mut(), &json!({ "stage": "match", "loading_frames": 0 })).expect("ok");
        assert_eq!(now["loading_frames"], 0);
    }

    #[test]
    fn refusals_carry_their_reason() {
        let mut app = staged();
        let err = request(app.world_mut(), &json!({ "stage": "" })).expect_err("empty");
        assert_eq!(
            err.data
                .as_ref()
                .and_then(|d| d.get("reason"))
                .and_then(Value::as_str),
            Some(BAD_STAGE_NAME)
        );
        let mut plain = App::new();
        let err = request(plain.world_mut(), &json!({ "stage": "match" })).expect_err("no driver");
        assert_eq!(
            err.data
                .as_ref()
                .and_then(|d| d.get("reason"))
                .and_then(Value::as_str),
            Some(NO_STAGE_DRIVER)
        );
        assert!(request(app.world_mut(), &json!({})).is_err());
        let now = current(plain.world_mut(), &json!({})).expect("ok");
        assert_eq!(now["staged"], false);
    }
}
