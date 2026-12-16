// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol surface of a game's self-update (`regia_update`, ADR-14850; `book/agents/update.md`).
//!
//! - `update.status` reports how this install updates (`apply` or `check_only` with the player sentence), the
//!   running version, the last check's decision or error, whether a check runs, the install journal's phase and
//!   the version rolled back last.
//! - `update.check` starts a check in the background and returns at once; the answer shows in `update.status`.
//!
//! Neither method downloads or installs: the launcher, or a dedicated server's start, does that outside the running
//! game. Both are extension methods that `AgentPlugin` installs (`crate::install_builtin_extensions`); in an app
//! without `UpdatePlugin` they answer `{ plugin: false }`.
//!
//! Error reasons (`data.reason`): `invalid_value`, `unknown_field`.

use regia_app::prelude::*;
use regia_update::Updates;
use serde_json::{Value, json};

use crate::extension::AgentExtension;
use crate::protocol::{self, RpcError};
use crate::schema::{MethodSchema, Permission};

fn status_schema() -> MethodSchema {
    MethodSchema {
        name: "update.status",
        tool: "update_status",
        description: "Self-update state: install mode (apply or check_only and why), running version, the last check's decision or error, a running check, the install journal's phase and the rolled-back version.",
        params: &[],
        result: "{ plugin, mode, mode_text, current, launcher, platform, decision, offered, halt_message, error, checking, checks, journal_phase, bad_version }",
        mutating: false,
        permission: Permission::Read,
    }
}

fn check_schema() -> MethodSchema {
    MethodSchema {
        name: "update.check",
        tool: "update_check",
        description: "Start a background update check and return at once (never downloads or installs); read the answer with update.status.",
        params: &[],
        result: "{ plugin, started, checking }",
        mutating: true,
        permission: Permission::Play,
    }
}

/// Registers `update.status` and `update.check` on the world's [`AgentExtension`] (`AgentPlugin` calls this
/// through `crate::install_builtin_extensions`).
pub fn install_update_methods(world: &mut World) {
    let mut extension = world
        .get_resource::<AgentExtension>()
        .cloned()
        .unwrap_or_default();
    extension.register(status_schema(), update_status);
    extension.register(check_schema(), update_check);
    world.insert_resource(extension);
}

fn no_params(params: &Value) -> Result<(), RpcError> {
    let invalid = |reason: &str, message: String| RpcError {
        code: protocol::INVALID_PARAMS,
        message,
        data: Some(json!({
            "code": "F0002",
            "reason": reason,
            "hint": "see book/agents/update.md",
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

fn update_status(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    no_params(params)?;
    let Some(updates) = world.get_resource::<Updates>() else {
        return Ok(json!({ "plugin": false }));
    };
    let mut status = updates.status_json();
    if let Value::Object(map) = &mut status {
        map.insert("plugin".to_owned(), Value::Bool(true));
    }
    Ok(status)
}

fn update_check(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    no_params(params)?;
    let Some(mut updates) = world.get_resource_mut::<Updates>() else {
        return Ok(json!({ "plugin": false, "started": false, "checking": false }));
    };
    let started = updates.start_check();
    Ok(json!({ "plugin": true, "started": started, "checking": updates.checking() }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_the_plugin_both_methods_say_so_and_refuse_params() {
        let mut world = World::new();
        assert_eq!(
            update_status(&mut world, &Value::Null).ok(),
            Some(json!({ "plugin": false }))
        );
        assert_eq!(
            update_check(&mut world, &json!({})).ok(),
            Some(json!({ "plugin": false, "started": false, "checking": false }))
        );
        let err = update_status(&mut world, &json!({ "now": true })).err();
        let reason = err.and_then(|e| e.data).map(|d| d["reason"].clone());
        assert_eq!(reason, Some(json!("unknown_field")));
        let err = update_check(&mut world, &json!([1])).err();
        let reason = err.and_then(|e| e.data).map(|d| d["reason"].clone());
        assert_eq!(reason, Some(json!("invalid_value")));
    }
}
