// SPDX-License-Identifier: MPL-2.0
//! Diagnostics lines for hosted children that announced `accepts` (spec 146 § 10, ADR-16399).
//!
//! The editor sends `{"kind":"diagnostics","errors":N,"first":{…}}` only to a session that
//! listed `diagnostics`. The quiet window is the shared [`regia_agent::diag_push::PushWatch`]
//! clock, so a burst of Lua or build errors becomes one line.

use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;
use std::time::Instant;

pub use regia_agent::diag_push::AcceptsLine;
use regia_agent::diag_push::{
    DIAGNOSTICS_KIND, DIAGNOSTICS_LATEST_URI, PushWatch, child_diagnostics_line, classify_accepts,
    compose_diagnostics,
};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::code_reload::HotReloadDiagnostics;

/// Sessions that listed `diagnostics` in an `accepts` line.
fn accepted() -> &'static Mutex<HashMap<u64, BTreeSet<String>>> {
    static ACCEPTED: std::sync::OnceLock<Mutex<HashMap<u64, BTreeSet<String>>>> = std::sync::OnceLock::new();
    ACCEPTED.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Classify one decoded stdout line before the ordinary output parser.
#[must_use]
pub fn classify_line(value: &Value) -> AcceptsLine {
    classify_accepts(value)
}

/// Remember the kinds `session` accepted. Replaces any earlier list from that session.
pub fn set_accepts(session: u64, kinds: Vec<String>) {
    let mut map = accepted()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    map.insert(session, kinds.into_iter().collect());
}

/// Drop the kinds recorded for `session` (the session stopped).
pub fn clear_accepts(session: u64) {
    let mut map = accepted()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    map.remove(&session);
}

/// Whether `session` asked for diagnostics lines.
#[must_use]
pub fn accepts_diagnostics(session: u64) -> bool {
    let map = accepted()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    map.get(&session)
        .is_some_and(|kinds| kinds.contains(DIAGNOSTICS_KIND))
}

/// Clock for the child diagnostics watch. The origin is the first tick that asks.
#[derive(Resource)]
struct DiagPushClock {
    origin: Instant,
}

/// The shared watch, subscribed to the diagnostics resource for the life of the editor.
#[derive(Resource)]
struct ChildDiagWatch {
    watch: PushWatch,
}

impl ChildDiagWatch {
    fn new() -> Self {
        let mut watch = PushWatch::new();
        let _ = watch.subscribe(DIAGNOSTICS_LATEST_URI);
        Self { watch }
    }
}

/// One diagnostics line when the error projection has been quiet long enough, otherwise none.
///
/// The first observation is a baseline. Callers send the line only to sessions that accept it.
#[must_use]
pub fn due_line(world: &mut World) -> Option<Value> {
    let body = snapshot(world);
    let now_ms = now_ms(world);
    let notify = {
        let mut slot = world.get_resource_or_insert_with(ChildDiagWatch::new);
        slot.watch.observe(DIAGNOSTICS_LATEST_URI, &body, now_ms)
    };
    if !notify {
        return None;
    }
    child_diagnostics_line(&body)
}

fn now_ms(world: &mut World) -> u64 {
    let origin = world
        .get_resource_or_insert_with(|| DiagPushClock {
            origin: Instant::now(),
        })
        .origin;
    u64::try_from(origin.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn snapshot(world: &World) -> Value {
    let lua = lua_body(world);
    let build = build_body(world);
    let editor = editor_body(world);
    compose_diagnostics(editor.as_ref(), Some(&lua), Some(&build))
}

fn lua_body(world: &World) -> Value {
    let Some(mods) = world.get_resource::<regia_script_lua::LuaMods>() else {
        return json!({"errors": []});
    };
    let mut errors = Vec::new();
    for module in mods.iter() {
        for (call, error) in module.errors() {
            errors.push(json!({
                "mod": module.id(),
                "call": call,
                "code": error.code.code(),
                "message": error.message,
            }));
        }
    }
    json!({"errors": errors})
}

fn build_body(world: &World) -> Value {
    let items = world
        .get_resource::<HotReloadDiagnostics>()
        .map(|diagnostics| diagnostics.items.clone())
        .filter(|items| items.is_array())
        .unwrap_or_else(|| json!([]));
    json!({"diagnostics": items})
}

fn editor_body(world: &World) -> Option<Value> {
    let panel = world.get_resource::<crate::diagnostics_panel::DiagnosticsPanel>()?;
    let crash = panel.crash.as_ref().map(|crash| {
        json!({
            "source": crash.source,
            "headline": crash.headline,
            "block": crash.block,
        })
    });
    Some(json!({
        "crash": crash,
        "status": panel.status,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_round_trip_is_per_session() {
        let id = u64::MAX - 7;
        clear_accepts(id);
        assert!(!accepts_diagnostics(id));
        set_accepts(id, vec!["diagnostics".into(), "other".into()]);
        assert!(accepts_diagnostics(id));
        clear_accepts(id);
        assert!(!accepts_diagnostics(id));
    }

    #[test]
    fn an_invalid_accepts_line_is_invalid_and_a_message_is_not() {
        assert!(matches!(
            classify_line(&json!({"kind": "accepts", "kinds": ["diagnostics"], "x": true})),
            AcceptsLine::Invalid
        ));
        assert!(matches!(
            classify_line(&json!({"kind": "message", "text": "hi"})),
            AcceptsLine::NotAccepts
        ));
        assert!(matches!(
            classify_line(&json!({"kind": "accepts", "kinds": ["diagnostics"]})),
            AcceptsLine::Valid(_)
        ));
    }
}
