// SPDX-License-Identifier: MIT-0
//! Agent protocol surface for Regia Companion (`companion.*`, `book/agents/companion-app.md`).
//!
//! Registered on [`regia_agent::extension::AgentExtension`] in development builds (`feature = "agent"`).
//! Shipping store builds omit `regia_agent`.

use regia::app::prelude::*;
use regia_agent::extension::AgentExtension;
use regia_agent::protocol::{INTERNAL_ERROR, INVALID_PARAMS, NOT_FOUND, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use serde_json::{Value, json};

use crate::CompanionResource;
use crate::error::CompanionError;
use crate::state::{CompanionCore, Screen};
use crate::{APP_ID, APP_NAME, APP_VERSION, PUBLISHER};

const HINT: &str = "see book/agents/companion-app.md";

const fn param(
    name: &'static str,
    kind: &'static str,
    required: bool,
    description: &'static str,
) -> ParamSchema {
    ParamSchema {
        name,
        kind,
        required,
        description,
    }
}

const RECEIVE_PARAMS: &[ParamSchema] = &[
    param(
        "uri",
        "string",
        false,
        "Pairing URI (`regia-companion:1?...`). Supply either `uri` or `key_hex`.",
    ),
    param(
        "key_hex",
        "string",
        false,
        "64-hex pairing key for typed-code mDNS/Bonjour discovery.",
    ),
    param(
        "stop_after_new_chunks",
        "integer",
        false,
        "Optional chunk limit that pauses the receive for deterministic resume checks.",
    ),
];

const NAVIGATE_PARAMS: &[ParamSchema] = &[param(
    "screen",
    "string",
    true,
    "Target screen: `home`, `receiving`, `result`, `settings`, or `about`.",
)];

const fn schema(
    name: &'static str,
    tool: &'static str,
    description: &'static str,
    params: &'static [ParamSchema],
    result: &'static str,
    mutating: bool,
    permission: Permission,
) -> MethodSchema {
    MethodSchema {
        name,
        tool,
        description,
        params,
        result,
        mutating,
        permission,
    }
}

/// Every `companion.*` agent method registered by [`install`].
pub const COMPANION_METHODS: &[&str] = &[
    "companion.state",
    "companion.games",
    "companion.transfer",
    "companion.receive",
    "companion.resume",
    "companion.cancel",
    "companion.forward",
    "companion.confirm_import",
    "companion.clear_cache",
    "companion.navigate",
];

fn rpc_err(reason: &str, message: String) -> RpcError {
    let (code, regia) = match reason {
        "companion_io" => (INTERNAL_ERROR, "F0001"),
        "companion_not_running" | "companion_no_pending_bundle" | "companion_no_paused_transfer" => {
            (NOT_FOUND, "F0003")
        }
        _ => (INVALID_PARAMS, "F0002"),
    };
    let mut err = RpcError::new(code, regia, message, HINT);
    if let Some(Value::Object(data)) = err.data.as_mut() {
        data.insert("reason".to_owned(), Value::String(reason.to_owned()));
    }
    err
}

fn from_err(err: CompanionError) -> RpcError {
    rpc_err(err.reason_code(), err.to_string())
}

fn expect_no_params(params: &Value) -> Result<(), RpcError> {
    match params {
        Value::Null => Ok(()),
        Value::Object(map) if map.is_empty() => Ok(()),
        Value::Object(map) => {
            let first = map.keys().next().map_or("", String::as_str);
            Err(rpc_err(
                "unknown_field",
                format!("unexpected parameter `{first}`"),
            ))
        }
        _ => Err(rpc_err("invalid_value", "params must be an object".to_owned())),
    }
}

/// Pure JSON dispatcher for `companion.*` methods so headless integration tests can exercise the
/// full protocol surface with or without a WebSocket listener.
pub fn dispatch_method(core: &mut CompanionCore, method: &str, params: &Value) -> Result<Value, RpcError> {
    match method {
        "companion.state" => {
            expect_no_params(params)?;
            core.poll();
            let storage = core.storage_summary();
            Ok(json!({
                "app": {
                    "name": APP_NAME,
                    "id": APP_ID,
                    "version": APP_VERSION,
                    "publisher": PUBLISHER,
                },
                "screen": core.screen().as_str(),
                "settings_section": core.settings_section(),
                "storage": {
                    "staged_bytes": storage.staged_bytes,
                    "partial_bytes": storage.partial_bytes,
                    "file_count": storage.file_count,
                },
                "games": core.games(),
                "transfer": core.transfer(),
                "privacy": {
                    "collects_data": false,
                    "uploads_bundles": false,
                },
            }))
        }
        "companion.games" => {
            expect_no_params(params)?;
            core.poll();
            Ok(json!({ "games": core.games() }))
        }
        "companion.transfer" => {
            expect_no_params(params)?;
            core.poll();
            Ok(serde_json::to_value(core.transfer())
                .map_err(|err| rpc_err("companion_io", err.to_string()))?)
        }
        "companion.receive" => {
            let Some(map) = params.as_object() else {
                return Err(rpc_err("invalid_value", "params must be an object".to_owned()));
            };
            for key in map.keys() {
                if !matches!(key.as_str(), "uri" | "key_hex" | "stop_after_new_chunks") {
                    return Err(rpc_err("unknown_field", format!("unknown parameter `{key}`")));
                }
            }
            let uri = match map.get("uri") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.as_str()),
                Some(_) => return Err(rpc_err("invalid_value", "`uri` must be a string".to_owned())),
            };
            let key_hex = match map.get("key_hex") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.as_str()),
                Some(_) => return Err(rpc_err("invalid_value", "`key_hex` must be a string".to_owned())),
            };
            let stop_after = match map.get("stop_after_new_chunks") {
                None | Some(Value::Null) => None,
                Some(v) => {
                    let n = v.as_u64().and_then(|u| u32::try_from(u).ok()).ok_or_else(|| {
                        rpc_err(
                            "invalid_value",
                            "`stop_after_new_chunks` must be a non-negative 32-bit integer".to_owned(),
                        )
                    })?;
                    Some(n)
                }
            };
            match (uri, key_hex) {
                (Some(uri), None) => core.start_receive_uri(uri, stop_after).map_err(from_err)?,
                (None, Some(key)) => {
                    if stop_after.is_some() {
                        return Err(rpc_err(
                            "companion_bad_params",
                            "`stop_after_new_chunks` requires `uri`".to_owned(),
                        ));
                    }
                    core.start_receive_typed_code(key).map_err(from_err)?;
                }
                _ => {
                    return Err(rpc_err(
                        "companion_bad_params",
                        "provide either `uri` or `key_hex`, not both".to_owned(),
                    ));
                }
            }
            Ok(json!({ "started": true, "transfer": core.transfer() }))
        }
        "companion.resume" => {
            expect_no_params(params)?;
            core.resume_transfer().map_err(from_err)?;
            Ok(json!({ "resumed": true, "transfer": core.transfer() }))
        }
        "companion.cancel" => {
            expect_no_params(params)?;
            core.cancel_transfer().map_err(from_err)?;
            Ok(json!({ "cancelled": true }))
        }
        "companion.forward" => {
            expect_no_params(params)?;
            let outcome = core.forward_pending().map_err(from_err)?;
            Ok(json!({
                "outcome": format!("{outcome:?}"),
                "transfer": core.transfer(),
            }))
        }
        "companion.confirm_import" => {
            expect_no_params(params)?;
            let freed_bytes = core.confirm_import().map_err(from_err)?;
            Ok(json!({
                "confirmed": true,
                "freed_bytes": freed_bytes,
                "transfer": core.transfer(),
            }))
        }
        "companion.clear_cache" => {
            expect_no_params(params)?;
            let freed_bytes = core.clear_cache().map_err(from_err)?;
            Ok(json!({
                "cleared": true,
                "freed_bytes": freed_bytes,
                "storage": core.storage_summary(),
            }))
        }
        "companion.navigate" => {
            let Some(map) = params.as_object() else {
                return Err(rpc_err("invalid_value", "params must be an object".to_owned()));
            };
            for key in map.keys() {
                if key != "screen" {
                    return Err(rpc_err("unknown_field", format!("unknown parameter `{key}`")));
                }
            }
            let Some(screen) = map.get("screen").and_then(Value::as_str) else {
                return Err(rpc_err(
                    "companion_bad_params",
                    "`screen` string is required".to_owned(),
                ));
            };
            match screen {
                "home" => core.navigate(Screen::Home, false),
                "receiving" => core.navigate(Screen::Receiving, false),
                "result" => core.navigate(Screen::HandoffResult, false),
                "settings" => core.navigate(Screen::Settings, false),
                "about" => core.navigate(Screen::Settings, true),
                other => {
                    return Err(rpc_err(
                        "companion_bad_params",
                        format!("unknown screen `{other}`"),
                    ));
                }
            }
            Ok(json!({
                "screen": core.screen().as_str(),
                "settings_section": core.settings_section(),
            }))
        }
        other => Err(rpc_err(
            "companion_bad_params",
            format!("unknown method `{other}`"),
        )),
    }
}

fn call_world(world: &mut World, method: &str, params: &Value) -> Result<Value, RpcError> {
    let Some(mut res) = world.get_resource_mut::<CompanionResource>() else {
        return Err(rpc_err(
            "companion_not_running",
            "companion state missing".to_owned(),
        ));
    };
    dispatch_method(&mut res.core, method, params)
}

fn h_state(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    call_world(world, "companion.state", params)
}
fn h_games(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    call_world(world, "companion.games", params)
}
fn h_transfer(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    call_world(world, "companion.transfer", params)
}
fn h_receive(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    call_world(world, "companion.receive", params)
}
fn h_resume(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    call_world(world, "companion.resume", params)
}
fn h_cancel(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    call_world(world, "companion.cancel", params)
}
fn h_forward(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    call_world(world, "companion.forward", params)
}
fn h_confirm(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    call_world(world, "companion.confirm_import", params)
}
fn h_clear_cache(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    call_world(world, "companion.clear_cache", params)
}
fn h_navigate(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    call_world(world, "companion.navigate", params)
}

/// Registers every `companion.*` method on the world's [`AgentExtension`].
pub fn install(app: &mut App) {
    let world = app.world_mut();
    let mut ext = world
        .get_resource::<AgentExtension>()
        .cloned()
        .unwrap_or_default();
    let rows: [(MethodSchema, regia_agent::extension::AgentHandler); 10] = [
        (
            schema(
                "companion.state",
                "companion_state",
                "Current screen, storage summary, game catalog, active transfer snapshot, and privacy flags.",
                &[],
                "{ app, screen, settings_section, storage, games, transfer, privacy }",
                false,
                Permission::Read,
            ),
            h_state,
        ),
        (
            schema(
                "companion.games",
                "companion_games",
                "Local game list populated from verified regia-bundle/1 manifests (display name, icon hash, package id).",
                &[],
                "{ games }",
                false,
                Permission::Read,
            ),
            h_games,
        ),
        (
            schema(
                "companion.transfer",
                "companion_transfer",
                "Current transfer phase, resume state, byte counts, peer address, and pending hand-off state.",
                &[],
                "{ phase, active, resume_state, game_id, game_display_name, package_id, bundle_name, sha256, received_bytes, total_bytes, peer_address, error, staged_path, awaiting_confirm, can_resume, result_detail }",
                false,
                Permission::Read,
            ),
            h_transfer,
        ),
        (
            schema(
                "companion.receive",
                "companion_receive",
                "Start pulling a bundle from a pairing URI or 64-hex key using regia_handoff.",
                RECEIVE_PARAMS,
                "{ started, transfer }",
                true,
                Permission::Play,
            ),
            h_receive,
        ),
        (
            schema(
                "companion.resume",
                "companion_resume",
                "Resume a paused or interrupted transfer from committed .regia-part/.regia-bits files.",
                &[],
                "{ resumed, transfer }",
                true,
                Permission::Play,
            ),
            h_resume,
        ),
        (
            schema(
                "companion.cancel",
                "companion_cancel",
                "Cancel an active transfer or scanner session.",
                &[],
                "{ cancelled }",
                true,
                Permission::Play,
            ),
            h_cancel,
        ),
        (
            schema(
                "companion.forward",
                "companion_forward",
                "Hand the verified staged bundle to the target game via Android IMPORT_BUNDLE, iOS share sheet, or desktop sink.",
                &[],
                "{ outcome, transfer }",
                true,
                Permission::Play,
            ),
            h_forward,
        ),
        (
            schema(
                "companion.confirm_import",
                "companion_confirm_import",
                "Confirm the target game imported the bundle and delete the staged file from device storage.",
                &[],
                "{ confirmed, freed_bytes, transfer }",
                true,
                Permission::Play,
            ),
            h_confirm,
        ),
        (
            schema(
                "companion.clear_cache",
                "companion_clear_cache",
                "Delete idle cached and partial files in the staging directory while keeping games.json.",
                &[],
                "{ cleared, freed_bytes, storage }",
                true,
                Permission::Play,
            ),
            h_clear_cache,
        ),
        (
            schema(
                "companion.navigate",
                "companion_navigate",
                "Switch the companion UI screen (`home`, `receiving`, `result`, `settings`, `about`).",
                NAVIGATE_PARAMS,
                "{ screen, settings_section }",
                true,
                Permission::Play,
            ),
            h_navigate,
        ),
    ];
    for (row, handler) in rows {
        ext.register(row, handler);
    }
    world.insert_resource(ext);
}
