// SPDX-License-Identifier: MPL-2.0
//! `startup.report`: what this launch's start-up decided (ADR-16006; `book/agents/startup.md`).
//!
//! - The graphics start-up ladder ([`regia_render::startup_ladder`]): the rung the window device
//!   started on, the rung it landed on, every rung tried with its error, and the record file.
//! - The graphics backend choice the ladder ran for, and the last picked backend that failed to
//!   start with the safer choice on offer (ADR-16870).
//! - The open-files limit ([`regia_platform::open_files`]): raised, already enough, failed or
//!   unsupported, and the soft limit now.
//! - Whether network update checks are off for this run (`--no-update-check`,
//!   [`regia_core::update_check`]).
//!
//! An extension method that `AgentPlugin` installs (`crate::install_builtin_extensions`).
//!
//! Error reasons (`data.reason`): `invalid_value`, `unknown_field`.

use regia_app::prelude::*;
use serde_json::{Value, json};

use crate::extension::AgentExtension;
use crate::protocol::{self, RpcError};
use crate::schema::{MethodSchema, Permission};

fn report_schema() -> MethodSchema {
    MethodSchema {
        name: "startup.report",
        tool: "startup_report",
        description: "This launch's start-up decisions: the graphics start-up ladder rung the window device landed on (preferred, other_native, reduced, software) with every rung tried and its error, the rung record file, the graphics backend choice (auto or the user's pick), the picked backend that failed with the safer choice on offer, the open-files limit outcome and soft limit, and whether network update checks are off for this run.",
        params: &[],
        result: "{ ladder, start, rung, attempts: [{ rung, error }], record, backend_choice, picked_failure: { backend, error, offer } | null, open_files: { outcome, soft }, update_checks_disabled }",
        mutating: false,
        permission: Permission::Read,
    }
}

/// Registers `startup.report` on the world's [`AgentExtension`] (`AgentPlugin` calls this
/// through `crate::install_builtin_extensions`).
pub fn install_startup_methods(world: &mut World) {
    let mut extension = world
        .get_resource::<AgentExtension>()
        .cloned()
        .unwrap_or_default();
    extension.register(report_schema(), startup_report);
    world.insert_resource(extension);
}

fn no_params(params: &Value) -> Result<(), RpcError> {
    let invalid = |reason: &str, message: String| RpcError {
        code: protocol::INVALID_PARAMS,
        message,
        data: Some(json!({
            "code": "F0002",
            "reason": reason,
            "hint": "see book/agents/startup.md",
        })),
    };
    match params {
        Value::Null => Ok(()),
        Value::Object(map) => match map.keys().next() {
            Some(key) => Err(invalid(
                "unknown_field",
                format!("unknown field `{key}`; this method takes none"),
            )),
            None => Ok(()),
        },
        _ => Err(invalid("invalid_value", "params must be an object".to_owned())),
    }
}

/// A failed pick as JSON: `{ backend, error, offer }` (`startup.report` and the
/// `graphics_backend_failed` event).
pub(crate) fn pick_failure_json(failure: &regia_render::startup_ladder::BackendPickFailure) -> Value {
    json!({
        "backend": failure.backend.to_str(),
        "error": failure.error,
        "offer": failure.offer.name(),
    })
}

/// The report's JSON; `ladder` is false (and the rung fields null) before a window device climbed
/// the ladder in this process (headless hosts never do).
#[must_use]
pub fn startup_report_json() -> Value {
    let ladder = regia_render::startup_ladder::last_report();
    let attempts: Vec<Value> = ladder
        .as_ref()
        .map(|report| {
            report
                .attempts
                .iter()
                .map(|attempt| json!({ "rung": attempt.rung.name(), "error": attempt.error }))
                .collect()
        })
        .unwrap_or_default();
    let open_files = regia_platform::open_files::last_outcome();
    json!({
        "ladder": ladder.is_some(),
        "start": ladder.as_ref().map(|r| r.start.name()),
        "rung": ladder.as_ref().and_then(|r| r.landed).map(|rung| rung.name()),
        "attempts": attempts,
        "record": ladder.as_ref().and_then(|r| r.record.as_ref()).map(|p| p.display().to_string()),
        "backend_choice": ladder.as_ref().map(|r| r.choice.name()),
        "picked_failure": regia_render::startup_ladder::last_pick_failure()
            .as_ref()
            .map(pick_failure_json),
        "open_files": {
            "outcome": open_files.as_ref().map_or("not_run", |o| o.label()),
            "soft": open_files.as_ref().and_then(regia_platform::open_files::OpenFilesOutcome::soft),
        },
        "update_checks_disabled": regia_core::update_check::disabled(),
    })
}

fn startup_report(_world: &mut World, params: &Value) -> Result<Value, RpcError> {
    no_params(params)?;
    Ok(startup_report_json())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_report_has_every_key_and_refuses_params() {
        let mut world = World::new();
        let report = startup_report(&mut world, &Value::Null).unwrap_or_else(|err| panic!("{err:?}"));
        for key in [
            "ladder",
            "start",
            "rung",
            "attempts",
            "record",
            "backend_choice",
            "picked_failure",
            "open_files",
            "update_checks_disabled",
        ] {
            assert!(report.get(key).is_some(), "{key} missing from {report}");
        }
        let err = startup_report(&mut world, &json!({ "now": true })).err();
        let reason = err.and_then(|e| e.data).map(|d| d["reason"].clone());
        assert_eq!(reason, Some(json!("unknown_field")));
    }
}
