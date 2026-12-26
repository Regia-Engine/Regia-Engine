// SPDX-License-Identifier: MPL-2.0
//! Local edit calls in a session become edit-channel requests (spec 127 § 6.1, § 12): the six
//! replicating `editor.*` methods keep their names, schemas and handlers, and while a
//! [`CoeditSession`] exists their calls are packaged as GUID-addressed requests instead of being
//! applied directly. On the host the request runs through the host pipeline at once (one undo
//! entry, then a `commit` to every participant); on a participant it is sent to the host and the
//! edit lands when its `commit` comes back. Without a session the original handler runs, unchanged.
//!
//! `dry_run: true` calls are not packaged: they validate against the local world and change
//! nothing. `editor.duplicate` is refused in a session (its host-assigned copy GUIDs have no
//! request form yet).

use std::collections::BTreeMap;
use std::sync::OnceLock;

use regia_agent::extension::AgentExtension;
use regia_agent::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError};
use regia_core::id::Guid;
use regia_ecs::prelude::*;
use regia_scene::prelude::EntityGuid;
use serde_json::{Map, Value, json};

use super::ecs::EcsEditWorld;
use super::frame::{Capability, RequestId, ResultFrame, SCHEMA_MISMATCH};
use super::host::command_from_request;
use super::{CoeditSession, Refusal, SCOPE, TARGET_GONE};

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

/// The replicating methods this module routes, plus `editor.duplicate` (refused in a session).
pub const ROUTED: &[&str] = &[
    "editor.set_property",
    "editor.spawn",
    "editor.delete",
    "editor.reparent",
    "editor.add_component",
    "editor.remove_component",
    "editor.duplicate",
];

/// The local handlers, captured once from the editor's method table.
fn originals() -> &'static BTreeMap<&'static str, Handler> {
    static ORIGINALS: OnceLock<BTreeMap<&'static str, Handler>> = OnceLock::new();
    ORIGINALS.get_or_init(|| {
        crate::agent_ext::all_methods()
            .into_iter()
            .filter(|(schema, _)| ROUTED.contains(&schema.name))
            .map(|(schema, handler)| (schema.name, handler))
            .collect()
    })
}

/// Re-registers the routed methods on `extension` with the session-aware handlers. Schemas are
/// the originals' (the method table and its snapshot do not change).
pub fn register(extension: &mut AgentExtension) {
    let wrappers: [(&str, Handler); 7] = [
        ("editor.set_property", set_property),
        ("editor.spawn", spawn),
        ("editor.delete", delete),
        ("editor.reparent", reparent),
        ("editor.add_component", add_component),
        ("editor.remove_component", remove_component),
        ("editor.duplicate", duplicate),
    ];
    let schemas: BTreeMap<&str, _> = crate::agent_ext::all_methods()
        .into_iter()
        .filter(|(schema, _)| ROUTED.contains(&schema.name))
        .map(|(schema, _)| (schema.name, schema))
        .collect();
    for (name, wrapper) in wrappers {
        if let Some(schema) = schemas.get(name) {
            extension.register(schema.clone(), wrapper);
        }
    }
}

fn set_property(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    route(world, "editor.set_property", params)
}

fn spawn(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    route(world, "editor.spawn", params)
}

fn delete(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    route(world, "editor.delete", params)
}

fn reparent(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    route(world, "editor.reparent", params)
}

fn add_component(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    route(world, "editor.add_component", params)
}

fn remove_component(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    route(world, "editor.remove_component", params)
}

fn duplicate(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    route(world, "editor.duplicate", params)
}

/// A session refusal as an agent error: `data.code` is the protocol code, `data.data` the
/// recovery data (current revisions, the blocking entity, ...).
#[must_use]
pub fn refusal_error(refusal: &Refusal) -> RpcError {
    coded_error(refusal.code, &refusal.message, &refusal.data)
}

fn coded_error(code: &str, message: &str, data: &Value) -> RpcError {
    let rpc = if code == TARGET_GONE {
        NOT_FOUND
    } else {
        INVALID_PARAMS
    };
    let mut error = RpcError::new(
        rpc,
        code,
        message,
        "Read book/agents/co-editing.md: refresh (editor.collab_participants) and resubmit.",
    );
    if !data.is_null()
        && let Some(Value::Object(fields)) = error.data.as_mut()
    {
        fields.insert("data".into(), data.clone());
    }
    error
}

fn schema(message: impl Into<String>) -> RpcError {
    refusal_error(&Refusal::new(SCHEMA_MISMATCH, message))
}

fn route(world: &mut World, method: &'static str, params: &Value) -> Result<Value, RpcError> {
    let original = originals()
        .get(method)
        .copied()
        .ok_or_else(|| RpcError::internal(format!("{method} has no local handler")))?;
    let live = world
        .get_resource::<CoeditSession>()
        .is_some_and(CoeditSession::live);
    if !live || params.get("dry_run").and_then(Value::as_bool) == Some(true) {
        return original(world, params);
    }
    let wire = package(world, method, params)?;
    let (affected, spawned) = if method == "editor.duplicate" {
        (
            serde_json::from_value(wire["guids"].clone()).map_err(|e| schema(format!("{e}")))?,
            None,
        )
    } else {
        let command = command_from_request(method, &wire, Guid::new_random).map_err(|r| refusal_error(&r))?;
        let spawned = match &command {
            super::frame::EditCommand::Spawn { guid, .. } => Some(*guid),
            _ => None,
        };
        (
            super::EditWorld::targets(&mut EcsEditWorld(world), &command),
            spawned,
        )
    };
    let Some(mut session) = world.remove_resource::<CoeditSession>() else {
        return original(world, params);
    };
    let answer = match &mut session {
        CoeditSession::Host { host, .. } => {
            super::session::sync_host_document(world, host);
            let request = host.local_request(RequestId::new_random(), method, wire, affected);
            let result = host.submit_local(request, &mut EcsEditWorld(world));
            committed(world, method, spawned, &result)
        }
        CoeditSession::Client { client, .. } => {
            // Before `welcome` the scope is not known yet: the request queues until the binding.
            if client.participant().is_some() && !client.scope().contains(&Capability::Edit) {
                Err(refusal_error(&Refusal::new(
                    SCOPE,
                    format!("{method} needs the `edit` capability; this participant observes"),
                )))
            } else {
                let id = client.submit(method, wire, affected);
                Ok(json!({
                    "request_id": id.as_str(),
                    "pending": true,
                    "guid": spawned,
                    "undoable": true,
                }))
            }
        }
    };
    world.insert_resource(session);
    // The edit came through the channel, so its undo state is not an outside change. The open
    // level is left for the pump: a switch in this same frame is still outside the channel.
    super::session::mark_seen_edit(world);
    answer
}

/// The host's answer: the committed edit in the shape the local method returns its key fields,
/// plus the request id and commit sequence; a refusal as an agent error.
fn committed(
    world: &World,
    method: &str,
    spawned: Option<Guid>,
    result: &ResultFrame,
) -> Result<Value, RpcError> {
    if let Some(code) = &result.code {
        return Err(coded_error(code, &result.message, &result.data));
    }
    let mut out = json!({
        "request_id": result.request_id.as_ref().map(RequestId::as_str),
        "seq": result.seq,
        "pending": false,
        "undoable": true,
    });
    if method == "editor.duplicate" {
        out["copies"] = result.data["copies"].clone();
    }
    let spawned = serde_json::from_value(result.data["spawned"].clone())
        .ok()
        .or(spawned);
    if method == "editor.spawn"
        && let Some(guid) = spawned
    {
        out["guid"] = json!(guid);
        out["entity"] = json!(entity_of(world, guid).map(Entity::to_bits));
    }
    Ok(out)
}

fn entity_of(world: &World, guid: Guid) -> Option<Entity> {
    let mut query = world.try_query::<(Entity, &EntityGuid)>()?;
    query.iter(world).find(|(_, g)| g.0 == guid).map(|(e, _)| e)
}

/// The GUID of the live entity `bits` names (ids from before an undo follow the re-spawned one).
fn guid_of(world: &World, bits: &Value, what: &str) -> Result<Guid, RpcError> {
    let bits = bits
        .as_u64()
        .ok_or_else(|| RpcError::wrong_type(what, "an entity id (number)"))?;
    crate::command::resolve_entity(world, bits)
        .and_then(|entity| world.get::<EntityGuid>(entity))
        .map(|g| g.0)
        .filter(|g| !g.is_nil())
        .ok_or_else(|| {
            refusal_error(&Refusal::with_data(
                TARGET_GONE,
                format!("{what} {bits} is not a saved entity with a guid"),
                json!({ "entity": bits }),
            ))
        })
}

/// The entity ids of `key` (one id or an array), or the editor selection when absent.
fn guids_of(world: &World, params: &Value, single: &str, many: &str) -> Result<Vec<Guid>, RpcError> {
    if let Some(one) = params.get(single).filter(|v| !v.is_null()) {
        return Ok(vec![guid_of(world, one, single)?]);
    }
    if let Some(list) = params.get(many).filter(|v| !v.is_null()) {
        let list = list
            .as_array()
            .ok_or_else(|| RpcError::wrong_type(many, "an array of entity ids"))?;
        return list.iter().map(|v| guid_of(world, v, many)).collect();
    }
    let selection = world
        .get_resource::<crate::selection::Selection>()
        .map(|s| s.entities().to_vec())
        .unwrap_or_default();
    selection
        .into_iter()
        .map(|e| guid_of(world, &json!(e.to_bits()), many))
        .collect()
}

/// Refuses a local parameter the request form cannot carry, so a session never applies a
/// different edit than the call asked for.
fn refuse_unsupported(method: &str, params: &Value, keys: &[&str]) -> Result<(), RpcError> {
    match keys
        .iter()
        .find(|key| params.get(**key).is_some_and(|v| !v.is_null()))
    {
        Some(key) => Err(schema(format!(
            "`{key}` of {method} does not replicate in a co-editing session"
        ))),
        None => Ok(()),
    }
}

fn copy(params: &Value, out: &mut Map<String, Value>, key: &str) {
    if let Some(value) = params.get(key).filter(|v| !v.is_null()) {
        out.insert(key.into(), value.clone());
    }
}

/// The GUID-addressed request params of a local call (the host's wire form, `host.rs`).
fn package(world: &World, method: &str, params: &Value) -> Result<Value, RpcError> {
    let mut out = Map::new();
    match method {
        "editor.set_property" => {
            refuse_unsupported(method, params, &["entities", "expr"])?;
            let entity = params
                .get("entity")
                .ok_or_else(|| RpcError::invalid_params("`entity` is required in a co-editing session"))?;
            out.insert("guid".into(), json!(guid_of(world, entity, "entity")?));
            copy(params, &mut out, "component");
            copy(params, &mut out, "path");
            copy(params, &mut out, "value");
        }
        "editor.spawn" => {
            refuse_unsupported(method, params, &["rotation", "scale"])?;
            out.insert("guid".into(), json!(Guid::new_random()));
            copy(params, &mut out, "name");
            copy(params, &mut out, "translation");
            if let Some(parent) = params.get("parent").filter(|v| !v.is_null()) {
                out.insert("parent".into(), json!(guid_of(world, parent, "parent")?));
            }
        }
        "editor.duplicate" | "editor.delete" => {
            if method == "editor.duplicate" {
                copy(params, &mut out, "offset");
            }
            let guids = guids_of(world, params, "entity", "entities")?;
            out.insert("guids".into(), json!(guids));
        }
        "editor.reparent" => {
            refuse_unsupported(method, params, &["keep_world"])?;
            let guids = guids_of(world, params, "entity", "entities")?;
            let [guid] = guids.as_slice() else {
                return Err(schema(
                    "editor.reparent moves one entity per request in a co-editing session",
                ));
            };
            out.insert("guid".into(), json!(guid));
            if let Some(parent) = params.get("parent").filter(|v| !v.is_null()) {
                out.insert("parent".into(), json!(guid_of(world, parent, "parent")?));
            }
        }
        "editor.add_component" | "editor.remove_component" => {
            let entity = params
                .get("entity")
                .ok_or_else(|| RpcError::invalid_params("`entity` is required"))?;
            out.insert("guid".into(), json!(guid_of(world, entity, "entity")?));
            copy(params, &mut out, "component");
            if method == "editor.add_component" {
                copy(params, &mut out, "value");
            }
        }
        other => return Err(schema(format!("{other} does not replicate"))),
    }
    Ok(Value::Object(out))
}
