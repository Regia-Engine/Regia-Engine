// SPDX-License-Identifier: MPL-2.0
//! Session controls shared by the agent and Collaboration window.
use regia_agent::extension::AgentHandler;
use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::id::Guid;
use regia_ecs::prelude::*;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::PathBuf;

use super::assets::{PushChunk, asset_codes};
use super::frame::{Capability, Frame, LeaseAction, MAX_AFFECTED};
use super::host::{EditHost, LogRow};
use super::leases::LeaseKey;
use super::session::HOST_PARTICIPANT as HOST_ID;
use super::{CoeditSession, NO_EDIT_CHANNEL, Refusal, SCOPE, files};
pub(super) use crate::collab::agent::{error, fields};

pub(super) fn project_root(world: &World) -> Option<PathBuf> {
    world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone())
}

fn refused(r: Refusal) -> RpcError {
    super::route::refusal_error(&r)
}

fn inactive() -> RpcError {
    error(NO_EDIT_CHANNEL, "Host or join a co-editing session first.")
}

fn session(world: &World) -> Result<&CoeditSession, RpcError> {
    world
        .get_resource::<CoeditSession>()
        .filter(|s| s.live())
        .ok_or_else(inactive)
}

fn unsigned(params: &Value, field: &str) -> Result<Option<u64>, RpcError> {
    params
        .get(field)
        .map(|v| {
            v.as_u64().ok_or_else(|| {
                error(
                    "collab_bad_params",
                    &format!("{field} must be an unsigned integer."),
                )
            })
        })
        .transpose()
}

pub(in crate::collab) fn edit_scope(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    fields(params, &["participant", "capabilities"])?;
    let only = unsigned(params, "participant")?;
    let caps: Option<Vec<Capability>> = params
        .get("capabilities")
        .map(|v| serde_json::from_value(v.clone()))
        .transpose()
        .map_err(|_| {
            error(
                "collab_bad_params",
                "Unknown capability or invalid capability list.",
            )
        })?;
    let ids: std::collections::BTreeSet<_> = world
        .get_resource::<crate::collab::Session>()
        .map(|p| {
            p.participants()
                .into_iter()
                .map(|p| p.id)
                .chain(p.pending().into_iter().filter_map(|p| p["id"].as_u64()))
                .collect()
        })
        .unwrap_or_default();
    let mut live = world.get_resource_mut::<CoeditSession>().ok_or_else(inactive)?;
    match &mut *live {
        CoeditSession::Host { host, .. } => {
            if only.is_some_and(|id| !ids.contains(&id)) {
                return Err(error(
                    "collab_unknown_participant",
                    "Refresh the participants list.",
                ));
            }
            if let Some(caps) = caps {
                host.set_scope(
                    only.ok_or_else(|| {
                        error(
                            "collab_bad_params",
                            "Setting capabilities requires a participant.",
                        )
                    })?,
                    caps,
                )
                .map_err(refused)?;
            }
            let rows: Vec<_> = ids
                .into_iter()
                .filter(|id| only.is_none_or(|wanted| wanted == *id))
                .map(|id| json!({"participant":id, "capabilities":host.staged_scope(id)}))
                .collect();
            Ok(json!({"applied":false, "epoch":host.epoch(), "scopes":rows}))
        }
        CoeditSession::Client { client, .. } => {
            if caps.is_some() {
                return Err(error("collab_not_host", "Only the host grants capabilities."));
            }
            let rows: Vec<_> = client
                .participant()
                .filter(|id| only.is_none_or(|wanted| wanted == *id))
                .map(|id| json!({"participant":id, "capabilities":client.scope()}))
                .into_iter()
                .collect();
            Ok(json!({"applied":false,"epoch":client.epoch(),"scopes":rows}))
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LockArgs {
    pub(super) action: String,
    #[serde(default)]
    pub(super) entities: Vec<Guid>,
}

fn lock(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let args: LockArgs =
        serde_json::from_value(params.clone()).map_err(|e| error("collab_bad_params", &e.to_string()))?;
    if args.entities.len() > MAX_AFFECTED {
        return Err(error("collab_too_many_targets", "At most 256 entities per call."));
    }
    if !matches!(args.action.as_str(), "acquire" | "release" | "release_all")
        || args.action != "release_all" && args.entities.is_empty()
    {
        return Err(error(
            "collab_bad_params",
            "Choose acquire or release with entities, or release_all.",
        ));
    }
    session(world)?;
    world.resource_scope(|world, mut live: Mut<CoeditSession>| match &mut *live {
        CoeditSession::Host { host, .. } => {
            let changed = host.lock(HOST_ID,&args.action,&args.entities,&mut super::ecs::EcsEditWorld(world)).map_err(refused)?;
            Ok(json!({"applied":false, "action":args.action, "changed":changed, "leases":host.holds.rows(host.step_count())}))
        }
        CoeditSession::Client { client, .. } => {
            if args.action == "acquire" && !client.scope().contains(&Capability::Edit) {return Err(error(SCOPE,"Acquiring a lease requires edit scope."));}
            let id = client.submit("editor.collab_lock", params.clone(), args.entities);
            Ok(json!({"applied":false,"action":args.action,"pending":true,"request_id":id,"leases":client.holds.rows(client.step_count())}))
        }
    })
}

fn locks(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    fields(params, &[])?;
    let (holds, step) = match session(world)? {
        CoeditSession::Host { host, .. } => (&host.holds, host.step_count()),
        CoeditSession::Client { client, .. } => (&client.holds, client.step_count()),
    };
    Ok(
        json!({"applied":false,"step":step,"digest":format!("{:016x}",holds.digest()),"leases":holds.rows(step)}),
    )
}

pub(super) fn log(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    fields(params, &["from", "count"])?;
    let from = unsigned(params, "from")?.unwrap_or(1);
    let count = unsigned(params, "count")?.unwrap_or(64);
    if !(1..=256).contains(&count) {
        return Err(error("collab_bad_params", "count must be 1 to 256."));
    }
    fn page<'a>(
        mut rows: impl Iterator<Item = &'a LogRow>,
        from: u64,
        count: u64,
        epoch: u64,
        seq: u64,
    ) -> Value {
        let first = rows.next();
        let page: Vec<_> = first
            .into_iter()
            .chain(rows)
            .filter(|r| r.seq >= from)
            .take(count as usize)
            .collect();
        json!({"applied":false,"epoch":epoch,"seq":seq,"first":first.map(|r|r.seq),"rows":page})
    }
    Ok(match session(world)? {
        CoeditSession::Host { host, .. } => page(host.log(), from, count, host.epoch(), host.sequence()),
        CoeditSession::Client { client, .. } => {
            page(client.log(), from, count, client.epoch(), client.sequence())
        }
    })
}

fn resync(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    fields(params, &[])?;
    match &mut *world.get_resource_mut::<CoeditSession>().ok_or_else(inactive)? {
        CoeditSession::Host { host, .. } => {
            Ok(json!({"applied":false,"requested":false,"syncing":false,"sequence":host.sequence()}))
        }
        CoeditSession::Client { client, .. } => {
            client.force_resync();
            Ok(
                json!({"applied":false,"requested":true,"syncing":client.syncing(),"sequence":client.sequence()}),
            )
        }
    }
}

pub(super) fn write_log(host: &EditHost, project: &std::path::Path) -> Result<(PathBuf, usize), Refusal> {
    let rows: Vec<_> = host.log().cloned().collect();
    files::write_export(project, host.epoch(), host.document(), host.sequence(), &rows)
}

pub(in crate::collab) fn export_log(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    fields(params, &["enabled"])?;
    let enabled = params
        .get("enabled")
        .map(|v| {
            v.as_bool()
                .ok_or_else(|| error("collab_bad_params", "enabled must be a boolean."))
        })
        .transpose()?;
    let project = project_root(world);
    let mut live = world.get_resource_mut::<CoeditSession>().ok_or_else(inactive)?;
    let CoeditSession::Host { host, .. } = &mut *live else {
        return Err(error("collab_not_host", "Only the host exports the session log."));
    };
    if enabled == Some(false) {
        host.export = false;
        return Ok(json!({"applied":false,"enabled":false,"path":null,"rows":0}));
    }
    if enabled.is_none() && !host.export {
        return Err(error("collab_export_off", "Enable the session log export first."));
    }
    let project = project.ok_or_else(|| error(files::NO_PROJECT, "Open a project to export the log."))?;
    let (path, rows) = write_log(host, &project).map_err(refused)?;
    host.export = true;
    Ok(
        json!({"applied":false,"enabled":true,"path":path.strip_prefix(&project).unwrap_or(&path),"rows":rows}),
    )
}
/// `editor.collab_assets` (spec 127 §§ 9, 12): manifest, status, claims, and chunked pull/push.
pub(super) fn assets(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    fields(
        params,
        &[
            "action",
            "path",
            "bytes_b64",
            "offset",
            "total_size",
            "blake3",
            "base_counter",
            "done",
            "is_meta",
        ],
    )?;
    let action = match params.get("action") {
        Some(Value::String(action)) => action.as_str(),
        _ => {
            return Err(error(
                asset_codes::BAD_PARAMS,
                "action must be status, manifest, pull, push, claim or release.",
            ));
        }
    };
    session(world)?;
    let project = project_root(world);

    let mut live = world.get_resource_mut::<CoeditSession>().ok_or_else(inactive)?;
    if let CoeditSession::Host { host, .. } = &mut *live {
        let step = host.step_count();
        match action {
            "status" => {
                let claims: Vec<Value> = host
                    .holds
                    .iter()
                    .filter_map(|(k, l)| match k {
                        LeaseKey::Path(path) => Some(json!({
                            "path": path,
                            "holder": l.holder,
                            "remaining_steps": l.expires.saturating_sub(step),
                        })),
                        LeaseKey::Entity(_) => None,
                    })
                    .collect();
                return Ok(json!({
                    "applied": false,
                    "action": "status",
                    "manifest_counter": host.assets.manifest().counter(),
                    "manifest_rows": host.assets.manifest().len(),
                    "manifest_digest": host.assets.manifest().digest(),
                    "claims": claims,
                    "transfers": host.assets.transfers(),
                }));
            }
            "manifest" => {
                if let Some(root) = project.as_deref() {
                    host.assets.manifest_mut().refresh(root).map_err(refused)?;
                }
                host.publish_manifest();
                let rows: Vec<_> = host.assets.manifest().rows().cloned().collect();
                return Ok(json!({
                    "applied": false,
                    "action": "manifest",
                    "manifest_counter": host.assets.manifest().counter(),
                    "digest": host.assets.manifest().digest(),
                    "rows": rows,
                }));
            }
            "claim" => {
                let raw_path = params
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| error(asset_codes::BAD_PARAMS, "claim requires path."))?;
                let assets = &mut host.assets;
                let path = assets
                    .claim(&mut host.holds, HOST_ID, raw_path, step)
                    .map_err(refused)?;
                host.broadcast(&host.lease_frame(LeaseKey::Path(path.clone()), HOST_ID, LeaseAction::Grant));
                return Ok(json!({
                    "applied": false,
                    "action": "claim",
                    "path": path,
                    "holder": HOST_ID,
                    "leases": host.holds.rows(step),
                }));
            }
            "release" => {
                let raw_path = params
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| error(asset_codes::BAD_PARAMS, "release requires path."))?;
                let assets = &mut host.assets;
                let path = assets
                    .release(&mut host.holds, HOST_ID, raw_path)
                    .map_err(refused)?;
                host.broadcast(&host.lease_frame(
                    LeaseKey::Path(path.clone()),
                    HOST_ID,
                    LeaseAction::Release,
                ));
                return Ok(json!({
                    "applied": false,
                    "action": "release",
                    "path": path,
                    "leases": host.holds.rows(step),
                }));
            }
            "pull" => {
                let raw_path = params
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| error(asset_codes::BAD_PARAMS, "pull requires path."))?;
                let offset = params.get("offset").and_then(Value::as_u64).unwrap_or(0);
                let is_meta = params.get("is_meta").and_then(Value::as_bool).unwrap_or(false);
                let Some(root) = project.as_deref() else {
                    return Err(error(files::NO_PROJECT, "Open a project first to pull assets."));
                };
                let mut payload = host
                    .assets
                    .pull_chunk(root, raw_path, is_meta, offset)
                    .map_err(refused)?;
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("applied".into(), json!(false));
                    obj.insert("action".into(), json!("pull"));
                }
                return Ok(payload);
            }
            "push" => {
                let raw_path = params
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| error(asset_codes::BAD_PARAMS, "push requires path."))?;
                let bytes_b64 = params
                    .get("bytes_b64")
                    .and_then(Value::as_str)
                    .ok_or_else(|| error(asset_codes::BAD_PARAMS, "push requires bytes_b64."))?;
                let offset = params.get("offset").and_then(Value::as_u64).unwrap_or(0);
                let is_meta = params.get("is_meta").and_then(Value::as_bool).unwrap_or(false);
                let done = params.get("done").and_then(Value::as_bool).unwrap_or(true);
                let base_counter = params.get("base_counter").and_then(Value::as_u64);
                let decoded_len = super::assets::base64_decode(bytes_b64).map_err(refused)?.len() as u64;
                let total_size = params
                    .get("total_size")
                    .and_then(Value::as_u64)
                    .unwrap_or_else(|| offset.saturating_add(decoded_len));
                let blake3 = match params.get("blake3").and_then(Value::as_str) {
                    Some(h) => h.to_owned(),
                    None if offset == 0 && done => {
                        let raw = super::assets::base64_decode(bytes_b64).map_err(refused)?;
                        super::assets::hash_bytes(&raw)
                    }
                    None => {
                        return Err(error(
                            asset_codes::BAD_PARAMS,
                            "Multi-chunk push requires blake3 digest.",
                        ));
                    }
                };
                let Some(root) = project.as_deref() else {
                    return Err(error(files::NO_PROJECT, "Open a project first to push assets."));
                };
                let chunk = PushChunk {
                    path: raw_path.to_owned(),
                    is_meta,
                    offset,
                    total_size,
                    blake3: blake3.clone(),
                    base_counter,
                    bytes_b64: bytes_b64.to_owned(),
                    done,
                };
                let assets = &mut host.assets;
                let committed = assets
                    .push_chunk(root, &host.holds, HOST_ID, &chunk)
                    .map_err(refused)?;
                if let Some(commit) = committed {
                    host.record_asset(&commit);
                    host.broadcast(&Frame::AssetAck {
                        path: commit.path.clone(),
                        offset: commit.size,
                        manifest_counter: commit.manifest_counter,
                    });
                    host.publish_manifest();
                    return Ok(json!({
                        "applied": false,
                        "action": "push",
                        "committed": true,
                        "path": commit.path,
                        "blake3": commit.blake3,
                        "size": commit.size,
                        "manifest_counter": commit.manifest_counter,
                    }));
                }
                return Ok(json!({
                    "applied": false,
                    "action": "push",
                    "committed": false,
                    "path": raw_path,
                    "offset": offset,
                    "manifest_counter": assets.manifest().counter(),
                }));
            }
            _ => {
                return Err(error(
                    asset_codes::BAD_PARAMS,
                    "action must be status, manifest, pull, push, claim or release.",
                ));
            }
        }
    }

    // Guest side: read mirrored manifest/claims, enforce scope on pull/push/claim/release.
    let CoeditSession::Client { client, .. } = &*live else {
        return Err(error(NO_EDIT_CHANNEL, "No edit channel is open."));
    };
    let scope = client.scope();
    match action {
        "status" => {
            let claims: Vec<Value> = client
                .holds
                .iter()
                .filter_map(|(k, holder)| match k {
                    LeaseKey::Path(path) => Some(json!({ "path": path, "holder": holder.holder })),
                    LeaseKey::Entity(_) => None,
                })
                .collect();
            Ok(json!({
                "applied": false,
                "action": "status",
                "manifest_counter": client.manifest_counter,
                "manifest_rows": client.manifest.len(),
                "manifest_digest": client.manifest_digest(),
                "claims": claims,
                "transfers": [],
            }))
        }
        "manifest" => {
            let rows: Vec<_> = client.manifest.clone();
            Ok(json!({
                "applied": false,
                "action": "manifest",
                "manifest_counter": client.manifest_counter,
                "digest": client.manifest_digest(),
                "rows": rows,
            }))
        }
        "pull" => {
            if !scope.contains(&Capability::AssetsRead) {
                return Err(refused(Refusal::with_data(
                    SCOPE,
                    "Pulling assets requires the assets_read capability.",
                    json!({ "action": "pull", "required": "assets_read" }),
                )));
            }
            let raw_path = params
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| error(asset_codes::BAD_PARAMS, "pull requires path."))?;
            super::assets::normalize_asset_path(raw_path).map_err(refused)?;
            Err(error(
                "collab_not_host",
                "Run asset transfers on the hosting editor.",
            ))
        }
        "push" | "claim" | "release" => {
            if !scope.contains(&Capability::AssetsWrite) {
                return Err(refused(Refusal::with_data(
                    SCOPE,
                    "Writing or claiming assets requires the assets_write capability.",
                    json!({ "action": action, "required": "assets_write" }),
                )));
            }
            let raw_path = params
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| error(asset_codes::BAD_PARAMS, "path is required."))?;
            super::assets::normalize_asset_path(raw_path).map_err(refused)?;
            Err(error(
                "collab_not_host",
                "Run asset transfers on the hosting editor.",
            ))
        }
        _ => Err(error(
            asset_codes::BAD_PARAMS,
            "action must be status, manifest, pull, push, claim or release.",
        )),
    }
}

const EXPORT_PARAMS: &[ParamSchema] = &[ParamSchema {
    name: "enabled",
    kind: "boolean",
    required: false,
    description: "Host only: turn the session-log export on or off; omit to write with the current setting.",
}];

const ARCHIVE_PARAMS: &[ParamSchema] = &[
    ParamSchema {
        name: "action",
        kind: "string",
        required: true,
        description: "list, open, rows or close.",
    },
    ParamSchema {
        name: "epoch",
        kind: "integer",
        required: false,
        description: "open: the session epoch whose archive to open (never a path).",
    },
    ParamSchema {
        name: "from",
        kind: "integer",
        required: false,
        description: "rows: first commit sequence to return (default 1).",
    },
    ParamSchema {
        name: "count",
        kind: "integer",
        required: false,
        description: "rows: rows to return, 1 to 256 (default 64).",
    },
    ParamSchema {
        name: "author",
        kind: "integer",
        required: false,
        description: "rows: keep only this participant's rows.",
    },
];

const SCOPE_PARAMS: &[ParamSchema] = &[
    ParamSchema {
        name: "participant",
        kind: "integer",
        required: false,
        description: "Pending or accepted participant id; omit to list every scope. Required when setting.",
    },
    ParamSchema {
        name: "capabilities",
        kind: "array",
        required: false,
        description: "Host only: new scope from observe, edit, assets_read, assets_write.",
    },
];
const LOCK_PARAMS: &[ParamSchema] = &[
    ParamSchema {
        name: "action",
        kind: "string",
        required: true,
        description: "acquire, release or release_all.",
    },
    ParamSchema {
        name: "entities",
        kind: "array",
        required: false,
        description: "Entity GUID strings, at most 256; required for acquire and release.",
    },
];
const LOG_PARAMS: &[ParamSchema] = &[
    ParamSchema {
        name: "from",
        kind: "integer",
        required: false,
        description: "First commit sequence to return (default 1).",
    },
    ParamSchema {
        name: "count",
        kind: "integer",
        required: false,
        description: "Rows to return, 1 to 256 (default 64).",
    },
];
const ASSETS_PARAMS: &[ParamSchema] = &[
    ParamSchema {
        name: "action",
        kind: "string",
        required: true,
        description: "status, manifest, pull, push, claim or release.",
    },
    ParamSchema {
        name: "path",
        kind: "string",
        required: false,
        description: "Project-relative path under assets/ or config/ (required for pull, push, claim, release).",
    },
    ParamSchema {
        name: "bytes_b64",
        kind: "string",
        required: false,
        description: "Base64-encoded chunk payload (at most 512 KiB decoded) for push.",
    },
    ParamSchema {
        name: "offset",
        kind: "integer",
        required: false,
        description: "Byte offset inside the file for chunked pull or push (default 0).",
    },
    ParamSchema {
        name: "total_size",
        kind: "integer",
        required: false,
        description: "Total file size in bytes for chunked push (at most 2 GiB).",
    },
    ParamSchema {
        name: "blake3",
        kind: "string",
        required: false,
        description: "Expected 64-hex BLAKE3 digest of the pushed file.",
    },
    ParamSchema {
        name: "base_counter",
        kind: "integer",
        required: false,
        description: "Expected manifest counter precondition for push.",
    },
    ParamSchema {
        name: "done",
        kind: "boolean",
        required: false,
        description: "Whether this chunk completes a push and triggers verification and atomic rename (default true).",
    },
    ParamSchema {
        name: "is_meta",
        kind: "boolean",
        required: false,
        description: "Whether pull or push targets the .meta sidecar of path (default false).",
    },
];

fn schema(
    name: &'static str,
    tool: &'static str,
    description: &'static str,
    params: &'static [ParamSchema],
    result: &'static str,
    permission: Permission,
) -> MethodSchema {
    MethodSchema {
        name,
        tool,
        description,
        params,
        result,
        mutating: permission != Permission::Read,
        permission,
    }
}

/// Co-editing method schemas and handlers for the editor's agent dispatcher.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, AgentHandler)> {
    let entries: [(MethodSchema, AgentHandler); 8] = [
        (
            schema(
                "editor.collab_edit_scope",
                "collab_edit_scope",
                "Read co-editing scopes, or (host) set a pending or accepted participant's capabilities.",
                SCOPE_PARAMS,
                "{ applied: false, epoch, scopes: [{ participant, capabilities }] }",
                Permission::EditScene,
            ),
            edit_scope,
        ),
        (
            schema(
                "editor.collab_lock",
                "collab_lock",
                "Acquire or release co-editing entity leases for this editor.",
                LOCK_PARAMS,
                "{ applied: false, action, changed, leases }",
                Permission::EditScene,
            ),
            lock,
        ),
        (
            schema(
                "editor.collab_locks",
                "collab_locks",
                "Read the co-editing lease table: key, holder, remaining steps.",
                &[],
                "{ applied: false, step, digest, leases: [{ entity | path, holder, remaining_steps, gesture }] }",
                Permission::Read,
            ),
            locks,
        ),
        (
            schema(
                "editor.collab_log",
                "collab_log",
                "Read a page of the co-editing session log.",
                LOG_PARAMS,
                "{ applied: false, epoch, seq, first, rows: [{ seq, author, method, affected, outcome, undo_of }] }",
                Permission::Read,
            ),
            log,
        ),
        (
            schema(
                "editor.collab_resync",
                "collab_resync",
                "Ask the host to resync this editor from its last applied commit.",
                &[],
                "{ applied: false, requested, syncing, sequence }",
                Permission::EditScene,
            ),
            resync,
        ),
        (
            schema(
                "editor.collab_export_log",
                "collab_export_log",
                "Host only: toggle and write the session-log export (no values, no asset bytes).",
                EXPORT_PARAMS,
                "{ applied: false, enabled, path, rows }",
                Permission::EditScene,
            ),
            export_log,
        ),
        (
            schema(
                "editor.collab_assets",
                "collab_assets",
                "Co-editing asset replication: status, manifest, path claims, and chunked pull/push.",
                ASSETS_PARAMS,
                "{ applied: false, action, manifest_counter, ... }",
                Permission::EditScene,
            ),
            assets,
        ),
        (
            schema(
                "editor.collab_archive",
                "collab_archive",
                "List, open, page or close exported session logs (read-only; never replays edits).",
                ARCHIVE_PARAMS,
                "{ applied: false, archives, truncated } | { applied: false, epoch, header, rows, canonical } | { applied: false, epoch, seq, first, rows } | { applied: false, closed }",
                Permission::Read,
            ),
            super::archive::archive,
        ),
    ];
    entries.into()
}
