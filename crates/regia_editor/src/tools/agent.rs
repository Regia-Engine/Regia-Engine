// SPDX-License-Identifier: MPL-2.0
//! The Tools agent surface (`book/agents/editor-tools.md`, ADR-1523).
//!
//! Agent-side methods list, launch, stop, call and drive tools; tool-side methods (called by a
//! launched tool with its scoped token) take work, answer calls, report progress and set the
//! panel view. Both act on the [`ToolHost`] resource the Tools panel draws, so a person and an
//! agent see one state.

use std::sync::Arc;
use std::time::{Duration, Instant};

use regia_agent::extension::{AgentDeferredHandler, DeferredReply};
use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_agent::scope::{ToolScope, current_caller};
use regia_agent::{AgentEventLog, AgentPermissions};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use super::grants::{self, TOOL_GRANT_CALLER, TOOL_GRANT_NO_PROJECT};
use super::host::{
    DEFAULT_CALL_TIMEOUT, LOG_LINES, LaunchAudience, MAX_CALL_TIMEOUT, MAX_POLL_WAIT, MAX_TEXT_BYTES,
    MAX_VIEW_ITEMS, TOOL_CALLER_REQUIRED, TOOL_ERROR, TaskState, ToolError, ToolHost, ToolTask, ViewItem,
    bad_params,
};
use super::manifest::{MAX_NAME_BYTES, ManifestSource, discovery_dirs, editor_version, version_refusal};
use crate::viewport_agent::Handler;

/// The `events.read` kind of a tool's progress records.
pub const PROGRESS_EVENT: &str = "tool_progress";

const TOOL: ParamSchema = ParamSchema {
    name: "tool",
    kind: "string",
    required: true,
    description: "The tool's manifest id (editor.tool_list).",
};

fn project_root(world: &World) -> Option<std::path::PathBuf> {
    world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|project| project.root.clone())
}

fn host(world: &mut World) -> Mut<'_, ToolHost> {
    world.get_resource_or_insert_with(ToolHost::default)
}

fn rpc(error: ToolError) -> RpcError {
    error.rpc()
}

fn str_param<'a>(params: &'a Value, name: &str) -> Result<&'a str, RpcError> {
    params
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params(format!("`{name}` (a string) is required")))
}

/// `timeout_ms` as a duration in `0..=max` (`default` when absent).
fn timeout_param(params: &Value, default: Duration, max: Duration) -> Result<Duration, RpcError> {
    match params.get("timeout_ms") {
        None => Ok(default),
        Some(value) => {
            let ms = value.as_u64().ok_or_else(|| {
                RpcError::invalid_params("`timeout_ms` must be a whole number of milliseconds")
            })?;
            let wait = Duration::from_millis(ms);
            if wait > max {
                return Err(RpcError::invalid_params(format!(
                    "`timeout_ms` is at most {}",
                    max.as_millis()
                )));
            }
            Ok(wait)
        }
    }
}

/// The scoped caller, required by the tool-side methods.
fn caller(world: &World, method: &str) -> Result<Arc<ToolScope>, RpcError> {
    current_caller(world).ok_or_else(|| {
        rpc(ToolError::new(
            TOOL_CALLER_REQUIRED,
            format!("{method} is called by a launched tool with its own token"),
        ))
    })
}

/// Launches `id` for an agent, autostart, or any headless run. A missing grant is an error and
/// no dialog is opened.
///
/// # Errors
///
/// The launch's [`ToolError`].
pub fn launch_tool(world: &mut World, id: &str) -> Result<(), ToolError> {
    launch_for(world, id, LaunchAudience::Unattended)
}

/// Launches `id` from the Tools panel. A headless editor is still unattended, so a missing
/// grant is an error there too.
///
/// # Errors
///
/// The launch's [`ToolError`]. A person who is shown the grant ask gets `Ok(())` and the
/// program stays stopped until they answer.
pub fn launch_tool_for_person(world: &mut World, id: &str) -> Result<(), ToolError> {
    let audience = if world.contains_resource::<crate::headless::HeadlessEditor>() {
        LaunchAudience::Unattended
    } else {
        LaunchAudience::Person
    };
    launch_for(world, id, audience)
}

fn launch_for(world: &mut World, id: &str, audience: LaunchAudience) -> Result<(), ToolError> {
    let project = project_root(world);
    let wake = world
        .get_resource::<crate::spacemouse::SpaceMouseWaker>()
        .map(|waker| Arc::clone(&waker.0));
    let inbox = {
        let mut host = host(world);
        host.ensure_discovered(project.as_deref());
        if let Some(wake) = wake.clone() {
            host.set_wake(wake);
        }
        host.ensure_listener(wake)?
    };
    if let Some(inbox) = inbox {
        world.insert_resource(inbox);
    }
    host(world).launch_for(id, project.as_deref(), audience)
}

/// `Last` (exclusive): re-reads the manifests when the project changes, autostarts tools that
/// ask for it (manifests outside the project, plus installed add-ons named in
/// `Regia.toml [extensions] start_on_open`, skipped in safe mode), and ticks the host.
pub fn tick_tools(world: &mut World) {
    let _span = tracing::trace_span!(target: "regia_editor", "tick_tools").entered();
    let project = project_root(world);
    let safe = crate::safe_mode::enabled(world);
    {
        let Some(mut host) = world.get_resource_mut::<ToolHost>() else {
            return;
        };
        host.ensure_discovered(project.as_deref());
        host.tick(Instant::now());
    }
    let autostart = if safe {
        Vec::new()
    } else {
        let extra = match (project.as_deref(), world.get_resource::<ToolHost>()) {
            (Some(root), Some(host)) => {
                let plan = crate::addon_manager::plan_start_on_open(world, root, host);
                for skip in &plan.skipped {
                    if skip.reason == "project_manifest_refused" {
                        tracing::warn!(
                            target: "regia_editor",
                            "start_on_open skipped `{}`: project manifests are never auto-launched",
                            skip.id
                        );
                    }
                }
                plan.eligible
            }
            _ => Vec::new(),
        };
        world
            .get_resource_mut::<ToolHost>()
            .map(|mut host| host.take_autostart_with(project.as_deref(), &extra))
            .unwrap_or_default()
    };
    for id in autostart {
        if let Err(error) = launch_tool(world, &id) {
            tracing::warn!(target: "regia_editor", "tool {id} did not autostart: {}", error.message);
        }
    }
    // Refresh the provided-method rows `agent.schema` and the tool search list (ADR-15305): only
    // tools whose process is live contribute, so a stopped tool's methods drop at once.
    let provided = world
        .get_resource::<ToolHost>()
        .map(|host| {
            host.running_manifests()
                .into_iter()
                .flat_map(|manifest| {
                    manifest
                        .provides
                        .iter()
                        .map(|method| provided_row(manifest, method))
                })
                .collect()
        })
        .unwrap_or_default();
    world.insert_resource(regia_agent::ProvidedMethods(provided));
}

/// The `agent.schema` row of one provided method, under its qualified `tool.<id>.<name>`
/// (ADR-1554): description, declared permission and an object parameter schema, so `find_tool` and
/// `describe_tool` surface it like any built-in method.
fn provided_row(manifest: &super::manifest::ToolManifest, method: &super::manifest::ProvidedMethod) -> Value {
    let properties: serde_json::Map<String, Value> = method
        .params
        .iter()
        .map(|param| {
            (
                param.name.clone(),
                json!({ "type": param.kind, "description": param.description }),
            )
        })
        .collect();
    let required: Vec<Value> = method
        .params
        .iter()
        .filter(|param| param.required)
        .map(|param| json!(param.name))
        .collect();
    json!({
        "name": super::manifest::qualified_name(&manifest.id, &method.name),
        "tool": "",
        "description": method.description,
        "permission": method.permission,
        "mutating": method.permission != "read",
        "params": { "type": "object", "properties": properties, "required": required },
        "result": "the tool's answer (tool_error with the tool's code on failure)",
    })
}

fn tool_json(host: &ToolHost, tool: &super::manifest::DiscoveredTool) -> Value {
    let id = tool.id();
    let status = host.status(&id);
    let refusal = version_refusal(tool, &editor_version());
    let (name, version, description, provides, panel, autostart) = match &tool.manifest {
        Ok(m) => (
            m.name.clone(),
            m.version.clone(),
            m.description.clone(),
            m.provides.iter().map(|p| p.name.clone()).collect::<Vec<_>>(),
            json!({ "title": m.title(), "url": m.panel.url }),
            tool.autostarts(),
        ),
        Err(_) => (
            id.clone(),
            String::new(),
            String::new(),
            Vec::new(),
            Value::Null,
            false,
        ),
    };
    json!({
        "id": id,
        "name": name,
        "version": version,
        "description": description,
        "source": tool.source.name(),
        "path": tool.path.display().to_string(),
        "valid": tool.manifest.is_ok(),
        "error": tool.manifest.as_ref().err(),
        "status": status.name(),
        "provides": provides,
        "panel": panel,
        "autostart": autostart,
        "launchable": tool.manifest.is_ok() && refusal.is_none(),
        "reason": refusal,
    })
}

/// `editor.tool_list { refresh }`.
fn tool_list(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let project = project_root(world);
    let refresh = params.get("refresh").and_then(Value::as_bool).unwrap_or(false);
    let mut host = host(world);
    if refresh {
        host.refresh(project.as_deref());
    } else {
        host.ensure_discovered(project.as_deref());
    }
    let tools: Vec<Value> = host
        .discovered()
        .iter()
        .map(|tool| tool_json(&host, tool))
        .collect();
    let mut seen = std::collections::BTreeSet::new();
    let mut dirs: Vec<Value> = Vec::new();
    for (dir, source) in discovery_dirs(project.as_deref()) {
        let text = dir.display().to_string();
        if seen.insert(text.clone()) {
            dirs.push(json!({ "dir": text, "source": source.name() }));
        }
    }
    for tool in host.discovered() {
        if tool.source != ManifestSource::Addon {
            continue;
        }
        let text = tool.dir().display().to_string();
        if seen.insert(text.clone()) {
            dirs.push(json!({ "dir": text, "source": tool.source.name() }));
        }
    }
    Ok(json!({ "tools": tools, "dirs": dirs }))
}

/// `editor.tool_status { tool, log_lines }`.
fn tool_status(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let id = str_param(params, "tool")?;
    let lines = params
        .get("log_lines")
        .and_then(Value::as_u64)
        .map_or(50, |n| usize::try_from(n).unwrap_or(LOG_LINES).min(LOG_LINES));
    let project = project_root(world);
    let mut host = host(world);
    host.ensure_discovered(project.as_deref());
    if host.find(id).is_none() && host.runtime(id).is_none() {
        return Err(rpc(ToolError::new(
            super::host::TOOL_UNKNOWN,
            format!("no tool manifest has id `{id}`"),
        )));
    }
    let status = host.status(id);
    let exit_code = match &status {
        super::host::ToolStatus::Exited(code) => json!(code),
        _ => Value::Null,
    };
    let failure = match &status {
        super::host::ToolStatus::Failed(message) | super::host::ToolStatus::Crashed(message) => {
            json!(message)
        }
        _ => Value::Null,
    };
    let runtime = host.runtime(id);
    Ok(json!({
        "tool": id,
        "status": status.name(),
        "exit_code": exit_code,
        "failure": failure,
        // A tool that exited (or never ran) is not connected, whatever it asked before
        // (ADR-1965: `exited` must not read `connected: true`).
        "connected": status.is_live() && runtime.is_some_and(|r| r.requests() > 0),
        "requests": runtime.map_or(0, super::host::ToolRuntime::requests),
        "launches": runtime.map_or(0, super::host::ToolRuntime::launches),
        "calls_in_flight": runtime.map_or(0, super::host::ToolRuntime::calls_in_flight),
        "queued": runtime.map_or(0, super::host::ToolRuntime::queued),
        "tasks": runtime.map_or_else(Vec::new, |r| r.tasks().iter().map(ToolTask::to_json).collect()),
        "view": runtime.map_or_else(Vec::new, |r| r.view().iter().map(ViewItem::to_json).collect()),
        "log": runtime.map_or_else(Vec::new, |r| r.log_tail(lines)),
        "selected": host.selected.as_deref() == Some(id),
    }))
}

/// Milliseconds from `now` to `at` (0 when `at` has passed).
fn ms_until(now: Instant, at: Instant) -> u64 {
    u64::try_from(at.saturating_duration_since(now).as_millis()).unwrap_or(u64::MAX)
}

/// One tool's crash-containment state for `editor.tool_health`.
fn health_json(host: &ToolHost, id: &str, now: Instant) -> Value {
    let status = host.status(id);
    let reason = match &status {
        super::host::ToolStatus::Failed(message) | super::host::ToolStatus::Crashed(message) => {
            json!(message)
        }
        _ => Value::Null,
    };
    let manifest = host.manifest(id).ok();
    let runtime = host.runtime(id);
    let restart = runtime.map_or_else(
        || manifest.map_or(Default::default(), |m| m.launch.restart),
        super::host::ToolRuntime::restart_policy,
    );
    let heartbeat = runtime.map_or_else(
        || manifest.and_then(|m| m.launch.heartbeat_secs),
        |r| r.heartbeat().map(|d| d.as_secs()),
    );
    let limits = runtime.map_or_else(
        || manifest.map(|m| m.launch.limits).unwrap_or_default(),
        super::host::ToolRuntime::limits,
    );
    let last_crash = runtime
        .and_then(super::host::ToolRuntime::last_crash)
        .map(|crash| {
            json!({
                "reason": crash.reason,
                "launch": crash.launch,
                "log": crash.log,
                "restarting": crash.restarting,
                "gave_up": crash.gave_up,
            })
        });
    json!({
        "tool": id,
        "status": status.name(),
        "reason": reason,
        "launches": runtime.map_or(0, super::host::ToolRuntime::launches),
        "restart": restart.name(),
        "restarts": runtime.map_or(0, super::host::ToolRuntime::restarts),
        "restart_in_ms": runtime.and_then(super::host::ToolRuntime::restart_at).map(|at| ms_until(now, at)),
        "heartbeat_secs": heartbeat,
        "last_seen_ms": runtime
            .filter(|_| status.is_live())
            .and_then(super::host::ToolRuntime::last_seen)
            .map(|seen| ms_until(seen, now)),
        "limits": {
            "memory_mb": limits.memory_mb,
            "cpu_secs": limits.cpu_secs,
            "enforced": status.is_live() && runtime.is_some_and(super::host::ToolRuntime::limits_enforced),
        },
        "dropped_log_lines": runtime.map_or(0, super::host::ToolRuntime::dropped_log_lines),
        "last_crash": last_crash,
    })
}

/// `editor.tool_health { tool }`: crash containment per tool (ADR-15345).
fn tool_health(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let wanted = params.get("tool").and_then(Value::as_str);
    let project = project_root(world);
    let mut host = host(world);
    host.ensure_discovered(project.as_deref());
    let now = Instant::now();
    let ids: Vec<String> = match wanted {
        Some(id) => {
            if host.find(id).is_none() && host.runtime(id).is_none() {
                return Err(rpc(ToolError::new(
                    super::host::TOOL_UNKNOWN,
                    format!("no tool manifest has id `{id}`"),
                )));
            }
            vec![id.to_string()]
        }
        None => host
            .discovered()
            .iter()
            .filter(|tool| tool.manifest.is_ok())
            .map(super::manifest::DiscoveredTool::id)
            .collect(),
    };
    let tools: Vec<Value> = ids.iter().map(|id| health_json(&host, id, now)).collect();
    Ok(json!({ "tools": tools }))
}

/// `editor.tool_methods { tool }`.
fn tool_methods(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let wanted = params.get("tool").and_then(Value::as_str);
    let project = project_root(world);
    let mut host = host(world);
    host.ensure_discovered(project.as_deref());
    if let Some(id) = wanted {
        host.manifest(id).map_err(rpc)?;
    }
    let methods: Vec<Value> = host
        .discovered()
        .iter()
        .filter_map(|tool| tool.manifest.as_ref().ok())
        .filter(|m| wanted.is_none_or(|id| m.id == id))
        .flat_map(|m| m.provides.iter().map(|p| p.to_json(&m.id)))
        .collect();
    Ok(json!({ "methods": methods }))
}

/// `editor.tool_grant { tool, allow }`. Records the manifest's current ask. A launched tool
/// cannot call it.
fn tool_grant(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if current_caller(world).is_some() {
        return Err(rpc(ToolError::new(
            TOOL_GRANT_CALLER,
            "a launched tool cannot record a grant for itself or for another tool",
        )));
    }
    let id = str_param(params, "tool")?;
    let allow = params
        .get("allow")
        .and_then(Value::as_bool)
        .ok_or_else(|| RpcError::invalid_params("`allow` (true or false) is required"))?;
    let Some(project) = project_root(world) else {
        return Err(rpc(ToolError::new(
            TOOL_GRANT_NO_PROJECT,
            "open a project before recording a tool grant",
        )));
    };
    let manifest = {
        let mut host = host(world);
        host.ensure_discovered(Some(project.as_path()));
        host.manifest(id).map_err(rpc)?.clone()
    };
    if !grants::asks_beyond_read(&manifest) {
        return Ok(json!({ "tool": id, "allow": allow, "stored": false, "read_only": true }));
    }
    grants::store(&project, &manifest, allow)
        .map_err(ToolError::from)
        .map_err(rpc)?;
    Ok(json!({ "tool": id, "allow": allow, "stored": true, "read_only": false }))
}

/// `editor.tool_grants { tool? }`.
fn tool_grants(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let Some(project) = project_root(world) else {
        return Err(rpc(ToolError::new(
            TOOL_GRANT_NO_PROJECT,
            "open a project before reading tool grants",
        )));
    };
    let tool = params.get("tool").and_then(Value::as_str);
    let rows = grants::list(&project, tool)
        .map_err(ToolError::from)
        .map_err(rpc)?;
    let grants: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            json!({
                "id": row.id,
                "allow": row.allow,
                "permissions": row.permissions,
                "methods": row.methods,
            })
        })
        .collect();
    Ok(json!({ "grants": grants }))
}

/// `editor.tool_launch { tool }`.
fn tool_launch(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let id = str_param(params, "tool")?;
    launch_tool(world, id).map_err(rpc)?;
    let host = host(world);
    Ok(json!({
        "tool": id,
        "status": host.status(id).name(),
        "endpoint": host.endpoint().map(|addr| format!("ws://{addr}")),
    }))
}

/// `editor.tool_stop { tool, force }`.
fn tool_stop(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let id = str_param(params, "tool")?;
    let force = params.get("force").and_then(Value::as_bool).unwrap_or(false);
    let mut host = host(world);
    host.stop(id, force, Instant::now()).map_err(rpc)?;
    Ok(json!({ "tool": id, "status": host.status(id).name(), "force": force }))
}

/// `editor.tool_click { tool, item }`.
fn tool_click(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let id = str_param(params, "tool")?;
    let item = str_param(params, "item")?;
    request_click(world, id, item).map_err(rpc)
}

/// Opens the shared confirmation dialog, or queues a click immediately for an ordinary button.
pub(super) fn request_click(world: &mut World, tool: &str, item: &str) -> Result<Value, ToolError> {
    let (label, confirm, launches, revision) = host(world).button_info(tool, item)?;
    if !confirm {
        host(world).click(tool, item)?;
        return Ok(json!({"tool":tool,"item":item,"queued":true}));
    }
    let dialog = format!("tool.{tool}.{item}");
    let tool = tool.to_owned();
    let item = item.to_owned();
    let answer = json!({"tool":tool,"item":item,"queued":false,"confirmation_required":true,"dialog":dialog});
    let request = crate::extension::ui_kit::ConfirmRequest::yes_no(
        dialog,
        "Confirm tool action",
        format!("{tool}: {label}?"),
        false,
    );
    crate::extension::ui_kit::confirm_with_permission(
        world,
        request,
        Some(Permission::Tools),
        move |world, answer| {
            if answer != "yes" {
                return;
            }
            let mut host = host(world);
            if host
                .button_info(&tool, &item)
                .is_ok_and(|(_, _, l, r)| l == launches && r == revision)
            {
                host.last_error = host.click_confirmed(&tool, &item).err().map(|e| e.message);
            }
        },
    )
    .map_err(|e| bad_params(e.to_string()))?;
    Ok(answer)
}

fn tool_confirm(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let tool = str_param(params, "tool")?;
    let item = str_param(params, "item")?;
    let accept = params
        .get("accept")
        .and_then(Value::as_bool)
        .ok_or_else(|| RpcError::invalid_params("`accept` (a boolean) is required"))?;
    crate::extension::ui_kit::answer_with_permission(
        world,
        &format!("tool.{tool}.{item}"),
        if accept { "yes" } else { "no" },
        Permission::Tools,
    )?;
    Ok(json!({"tool":tool,"item":item,"accept":accept,"answered":true}))
}

fn tool_change(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let tool = str_param(params, "tool")?;
    let item = str_param(params, "item")?;
    let value = params
        .get("value")
        .ok_or_else(|| RpcError::invalid_params("`value` is required"))?;
    let queued = host(world).change(tool, item, value.clone()).map_err(rpc)?;
    Ok(json!({"tool":tool,"item":item,"queued":queued}))
}

/// `editor.tool_panel { tool }`: select a tool and focus the Tools tab.
fn tool_panel(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let wanted = params.get("tool").and_then(Value::as_str);
    let project = project_root(world);
    let mut host = host(world);
    host.ensure_discovered(project.as_deref());
    if let Some(id) = wanted {
        if host.find(id).is_none() {
            return Err(rpc(ToolError::new(
                super::host::TOOL_UNKNOWN,
                format!("no tool manifest has id `{id}`"),
            )));
        }
        host.selected = Some(id.to_string());
    }
    host.focus_panel = true;
    Ok(json!({
        "selected": host.selected,
        "focused": true,
        "tools": host.discovered().len(),
    }))
}

/// `editor.tool_view_open { tool }`: open one tool's view in its own dock tab
/// (`Panel::ToolView(id)`, ADR-15350). Works for a missing tool too (the tab draws the
/// "not installed" stub).
fn tool_view_open(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let id = str_param(params, "tool")?;
    if !super::manifest::valid_id(id) {
        return Err(RpcError::invalid_params(format!(
            "`tool` {id:?} must be 1-{MAX_NAME_BYTES} bytes of a-z, 0-9, `_` and `-`"
        )));
    }
    let project = project_root(world);
    let (installed, title) = {
        let mut host = host(world);
        host.ensure_discovered(project.as_deref());
        match host.find(id) {
            Some(tool) => (
                true,
                match &tool.manifest {
                    Ok(manifest) => manifest.title().to_owned(),
                    Err(_) => format!("{id} (invalid)"),
                },
            ),
            None => (false, format!("{id} (not installed)")),
        }
    };
    let interned = super::panel::intern_tool_id(id);
    crate::editor_layout::LayoutRequests::push(
        world,
        crate::editor_layout::LayoutRequest::Open(crate::shell::Panel::ToolView(interned)),
    );
    Ok(json!({
        "tool": id,
        "tab_id": format!("{}{id}", crate::editor_layout::TOOL_VIEW_TAB_PREFIX),
        "installed": installed,
        "title": title,
    }))
}

/// `editor.tool_progress { task, label, fraction, state, message }` (tool side).
fn tool_progress(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let scope = caller(world, "editor.tool_progress")?;
    let id = str_param(params, "task")?;
    if id.is_empty() || id.len() > super::manifest::MAX_NAME_BYTES {
        return Err(RpcError::invalid_params("`task` must be 1-64 bytes"));
    }
    let state = match params.get("state").and_then(Value::as_str) {
        None => TaskState::Running,
        Some(name) => TaskState::parse(name).ok_or_else(|| {
            RpcError::invalid_params(format!(
                "`state` {name:?} must be running, done, failed or cancelled"
            ))
        })?,
    };
    let fraction = match params.get("fraction") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_f64()
                .filter(|f| f.is_finite())
                .ok_or_else(|| RpcError::invalid_params("`fraction` must be a finite number from 0 to 1"))?
                .clamp(0.0, 1.0) as f32,
        ),
    };
    let text = |key: &str| {
        params
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let task = ToolTask {
        id: id.to_string(),
        label: text("label"),
        fraction,
        state,
        message: text("message"),
        seq: 0,
    };
    let stored = host(world).progress(&scope, task).map_err(rpc)?;
    let frame = world
        .get_resource::<regia_app::prelude::Time>()
        .map_or(0, |t| t.frame_count());
    let mut record = stored.to_json();
    record["tool"] = json!(scope.tool);
    if let Some(mut log) = world.get_resource_mut::<AgentEventLog>() {
        log.push_host(frame, PROGRESS_EVENT, record.clone());
    }
    Ok(record)
}

/// `editor.tool_reply { call, result | error }` (tool side).
fn tool_reply(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let scope = caller(world, "editor.tool_reply")?;
    let call = params
        .get("call")
        .and_then(Value::as_u64)
        .ok_or_else(|| RpcError::invalid_params("`call` (the id from editor.tool_poll) is required"))?;
    let result = match (params.get("result"), params.get("error")) {
        (Some(result), None) => Ok(result.clone()),
        (None, Some(error)) => Err(tool_error(&scope.tool, error)),
        _ => {
            return Err(RpcError::invalid_params(
                "pass exactly one of `result` and `error`",
            ));
        }
    };
    host(world).reply(&scope, call, result).map_err(rpc)?;
    Ok(json!({ "call": call, "delivered": true }))
}

/// The caller's error for a tool's `error` reply: `tool_error` with the tool's message, and its
/// own code as `data.tool_code`.
fn tool_error(tool: &str, error: &Value) -> RpcError {
    let message = match error {
        Value::String(message) => message.clone(),
        other => other
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("the tool reported an error")
            .to_string(),
    };
    let mut rpc_error = rpc(ToolError::new(TOOL_ERROR, format!("{tool}: {message}")));
    if let Some(code) = error.get("code").and_then(Value::as_str)
        && let Some(data) = rpc_error.data.as_mut()
    {
        data["tool_code"] = json!(code);
    }
    rpc_error
}

/// `editor.tool_set_view { items }` (tool side).
fn tool_set_view(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let scope = caller(world, "editor.tool_set_view")?;
    let items = params
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::invalid_params("`items` (an array of view items) is required"))?;
    if items.len() > MAX_VIEW_ITEMS {
        return Err(RpcError::invalid_params("at most 256 view items"));
    }
    let parsed = items
        .iter()
        .enumerate()
        .map(|(index, item)| ViewItem::parse(item).map_err(|e| bad_params(format!("items[{index}]: {e}"))))
        .collect::<Result<Vec<_>, _>>()
        .map_err(rpc)?;
    let count = host(world).set_view(&scope, parsed).map_err(rpc)?;
    Ok(json!({ "items": count }))
}

/// `editor.tool_call { tool, method, params, timeout_ms }` (deferred): the declared permission is
/// checked against the project profile, and against the caller's scope when a tool calls.
fn tool_call(world: &mut World, params: &Value, reply: DeferredReply) -> Result<(), RpcError> {
    let id = str_param(params, "tool")?;
    let method = str_param(params, "method")?;
    let call_params = params.get("params").cloned().unwrap_or_else(|| json!({}));
    if !call_params.is_object() {
        return Err(RpcError::invalid_params("`params` must be an object"));
    }
    let timeout = timeout_param(params, DEFAULT_CALL_TIMEOUT, MAX_CALL_TIMEOUT)?;
    if timeout.is_zero() {
        return Err(RpcError::invalid_params("`timeout_ms` must be at least 1"));
    }
    let project = project_root(world);
    let declared = {
        let mut host = host(world);
        host.ensure_discovered(project.as_deref());
        let manifest = host.manifest(id).map_err(rpc)?;
        manifest
            .provided(method)
            .map(super::manifest::ProvidedMethod::permission)
    };
    if let Some(permission) = declared {
        let profile = world
            .get_resource::<AgentPermissions>()
            .cloned()
            .unwrap_or_default();
        if !profile.allows(permission) {
            return Err(profile.denied_error(permission));
        }
        if let Some(scope) = current_caller(world)
            && !scope.allows_permission(permission)
        {
            return Err(scope.denied_error(method, permission));
        }
    }
    host(world)
        .call(id, method, call_params, timeout, reply, Instant::now())
        .map_err(rpc)?;
    Ok(())
}

/// `editor.tool_poll { timeout_ms }` (tool side, deferred).
fn tool_poll(world: &mut World, params: &Value, reply: DeferredReply) -> Result<(), RpcError> {
    let scope = caller(world, "editor.tool_poll")?;
    let wait = timeout_param(params, Duration::ZERO, MAX_POLL_WAIT)?;
    host(world).poll(&scope, wait, reply, Instant::now()).map_err(rpc)
}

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

/// The synchronous Tools methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            schema(
                "editor.tool_list",
                "tool_list",
                "Editor tools: every manifest found (valid or not, with its error), its status and the directories searched.",
                &[ParamSchema {
                    name: "refresh",
                    kind: "boolean",
                    required: false,
                    description: "Re-read the manifest directories first.",
                }],
                "{ tools: [{id, name, version, description, source, path, valid, error, status, provides, panel, autostart, launchable, reason}], dirs: [{dir, source}] }",
                false,
                Permission::Read,
            ),
            tool_list as Handler,
        ),
        (
            schema(
                "editor.tool_status",
                "tool_status",
                "One editor tool's status, tasks, panel view, log tail and calls in flight.",
                &[
                    TOOL,
                    ParamSchema {
                        name: "log_lines",
                        kind: "integer",
                        required: false,
                        description: "Log lines to return (default 50, at most 200).",
                    },
                ],
                "{ tool, status, exit_code, failure, connected, requests, launches, calls_in_flight, queued, tasks, view, log, selected }",
                false,
                Permission::Read,
            ),
            tool_status as Handler,
        ),
        (
            schema(
                "editor.tool_health",
                "tool_health",
                "Crash containment of editor tools: status, crash reason and last log lines, restart policy and countdown, heartbeat, resource limits, dropped log lines.",
                &[ParamSchema {
                    name: "tool",
                    kind: "string",
                    required: false,
                    description: "Only this tool (default: every valid manifest).",
                }],
                "{ tools: [{tool, status, reason, launches, restart, restarts, restart_in_ms, heartbeat_secs, last_seen_ms, limits: {memory_mb, cpu_secs, enforced}, dropped_log_lines, last_crash: {reason, launch, log, restarting, gave_up}}] }",
                false,
                Permission::Read,
            ),
            tool_health as Handler,
        ),
        (
            schema(
                "editor.tool_methods",
                "tool_methods",
                "The methods editor tools provide (call them with editor.tool_call).",
                &[ParamSchema {
                    name: "tool",
                    kind: "string",
                    required: false,
                    description: "Only this tool's methods.",
                }],
                "{ methods: [{tool, name, description, permission, params}] }",
                false,
                Permission::Read,
            ),
            tool_methods as Handler,
        ),
        (
            schema(
                "editor.tool_launch",
                "tool_launch",
                "Launch an editor tool with a fresh scoped token (needs the tools permission).",
                &[TOOL],
                "{ tool, status, endpoint }",
                true,
                Permission::Tools,
            ),
            tool_launch as Handler,
        ),
        (
            schema(
                "editor.tool_stop",
                "tool_stop",
                "Stop an editor tool: a shutdown event, then a kill after 5 s (at once with force).",
                &[
                    TOOL,
                    ParamSchema {
                        name: "force",
                        kind: "boolean",
                        required: false,
                        description: "Kill at once.",
                    },
                ],
                "{ tool, status, force }",
                true,
                Permission::Tools,
            ),
            tool_stop as Handler,
        ),
        (
            schema(
                "editor.tool_click",
                "tool_click",
                "Press a button of an editor tool's panel view (the tool gets a click event).",
                &[
                    TOOL,
                    ParamSchema {
                        name: "item",
                        kind: "string",
                        required: true,
                        description: "The button's id (editor.tool_status view).",
                    },
                ],
                "{ tool, item, queued, confirmation_required?, dialog? }",
                true,
                Permission::Tools,
            ),
            tool_click as Handler,
        ),
        (
            schema(
                "editor.tool_change",
                "tool_change",
                "Change a current tool control. Validates its type and range; queues one change event only when the value differs.",
                &[
                    TOOL,
                    ParamSchema {
                        name: "item",
                        kind: "string",
                        required: true,
                        description: "Current control id.",
                    },
                    ParamSchema {
                        name: "value",
                        kind: "any",
                        required: true,
                        description: "String, finite number or boolean matching the control.",
                    },
                ],
                "{ tool, item, queued }",
                true,
                Permission::Tools,
            ),
            tool_change as Handler,
        ),
        (
            schema(
                "editor.tool_confirm",
                "tool_confirm",
                "Answer a pending tool-button confirmation. Requires tools, without requiring edit_scene. Other extension dialogs are refused.",
                &[
                    TOOL,
                    ParamSchema {
                        name: "item",
                        kind: "string",
                        required: true,
                        description: "The pending button id.",
                    },
                    ParamSchema {
                        name: "accept",
                        kind: "boolean",
                        required: true,
                        description: "true confirms; false cancels.",
                    },
                ],
                "{ tool, item, accept, answered }",
                true,
                Permission::Tools,
            ),
            tool_confirm as Handler,
        ),
        (
            schema(
                "editor.tool_panel",
                "tool_panel",
                "Show the Tools panel, optionally selecting a tool.",
                &[ParamSchema {
                    name: "tool",
                    kind: "string",
                    required: false,
                    description: "The tool to select.",
                }],
                "{ selected, focused, tools }",
                false,
                Permission::Read,
            ),
            tool_panel as Handler,
        ),
        (
            schema(
                "editor.tool_view_open",
                "tool_view_open",
                "Open one editor tool's view in its own dock tab (Panel::ToolView(id); shows a 'not installed' stub when missing).",
                &[TOOL],
                "{ tool, tab_id, installed, title }",
                false,
                Permission::Read,
            ),
            tool_view_open as Handler,
        ),
        (
            schema(
                "editor.tool_grant",
                "tool_grant",
                "Record a yes or no for an editor tool's current manifest ask in this project. A read-only tool stores nothing. A launched tool is refused.",
                &[
                    TOOL,
                    ParamSchema {
                        name: "allow",
                        kind: "boolean",
                        required: true,
                        description: "true records a yes for the manifest's permissions and method patterns; false records a no.",
                    },
                ],
                "{ tool, allow, stored, read_only }",
                true,
                Permission::EditScene,
            ),
            tool_grant as Handler,
        ),
        (
            schema(
                "editor.tool_grants",
                "tool_grants",
                "The project-local yes/no records for editor tools (one tool, or every tool when tool is omitted).",
                &[ParamSchema {
                    name: "tool",
                    kind: "string",
                    required: false,
                    description: "Only this tool's record.",
                }],
                "{ grants: [{id, allow, permissions, methods}] }",
                false,
                Permission::Read,
            ),
            tool_grants as Handler,
        ),
        (
            schema(
                "editor.tool_progress",
                "tool_progress",
                "Tool side: report a task's progress (shown in the Tools panel, recorded as a tool_progress event). An agent token answers tool_caller_required.",
                &[
                    ParamSchema {
                        name: "task",
                        kind: "string",
                        required: true,
                        description: "The task id (1-64 bytes); a new id adds a task.",
                    },
                    ParamSchema {
                        name: "label",
                        kind: "string",
                        required: false,
                        description: "What the panel shows (default: the id).",
                    },
                    ParamSchema {
                        name: "fraction",
                        kind: "number",
                        required: false,
                        description: "0 to 1; absent or null is indeterminate.",
                    },
                    ParamSchema {
                        name: "state",
                        kind: "string",
                        required: false,
                        description: "running (default), done, failed or cancelled.",
                    },
                    ParamSchema {
                        name: "message",
                        kind: "string",
                        required: false,
                        description: "The latest status line.",
                    },
                ],
                "{ task, label, fraction, state, message, tool }",
                false,
                Permission::Read,
            ),
            tool_progress as Handler,
        ),
        (
            schema(
                "editor.tool_reply",
                "tool_reply",
                "Tool side: answer a proxied call taken from editor.tool_poll. An agent token answers tool_caller_required.",
                &[
                    ParamSchema {
                        name: "call",
                        kind: "integer",
                        required: true,
                        description: "The call id: the whole number from the `call` event of editor.tool_poll.",
                    },
                    ParamSchema {
                        name: "result",
                        kind: "any",
                        required: false,
                        description: "The result (passed to the caller unchanged).",
                    },
                    ParamSchema {
                        name: "error",
                        kind: "any",
                        required: false,
                        description: "Instead of result: a message, or { message, code }.",
                    },
                ],
                "{ call, delivered }",
                false,
                Permission::Read,
            ),
            tool_reply as Handler,
        ),
        (
            schema(
                "editor.tool_set_view",
                "tool_set_view",
                "Tool side: replace the tool's panel view (heading, label, value, progress, button, link, separator, image, text_input, number_input, toggle, choice and row items). An agent token answers tool_caller_required.",
                &[ParamSchema {
                    name: "items",
                    kind: "array",
                    required: true,
                    description: "The whole view, replacing the old one: at most 256 items including row cells/buttons. Unknown kinds are skipped.",
                }],
                "{ items }",
                false,
                Permission::Read,
            ),
            tool_set_view as Handler,
        ),
    ]
}

/// The deferred Tools methods (registered with `AgentExtension::register_deferred`).
#[must_use]
pub fn deferred_methods() -> Vec<(MethodSchema, AgentDeferredHandler)> {
    vec![
        (
            schema(
                "editor.tool_call",
                "tool_call",
                "Call a method an editor tool provides (editor.tool_methods); the tool's answer passes through.",
                &[
                    TOOL,
                    ParamSchema {
                        name: "method",
                        kind: "string",
                        required: true,
                        description: "The provided method's name.",
                    },
                    ParamSchema {
                        name: "params",
                        kind: "object",
                        required: false,
                        description: "Its parameters (default {}).",
                    },
                    ParamSchema {
                        name: "timeout_ms",
                        kind: "integer",
                        required: false,
                        description: "How long to wait for the tool (default 25000, at most 600000).",
                    },
                ],
                "the tool's result",
                true,
                Permission::Read,
            ),
            tool_call as AgentDeferredHandler,
        ),
        (
            schema(
                "editor.tool_poll",
                "tool_poll",
                "Tool side: take queued work (calls, clicks, shutdown); waits up to timeout_ms when there is none. An agent token answers tool_caller_required.",
                &[ParamSchema {
                    name: "timeout_ms",
                    kind: "integer",
                    required: false,
                    description: "How long to wait for work (default 0, at most 60000).",
                }],
                "{ events: [{kind: call|click|change|shutdown, ...}] }",
                false,
                Permission::Read,
            ),
            tool_poll as AgentDeferredHandler,
        ),
    ]
}

fn view_id_shape() -> Value {
    json!({"type":"string","minLength":1,"maxLength":MAX_NAME_BYTES})
}

/// The JSON Schema of one view item, one alternative per kind (the shapes [`ViewItem::parse`]
/// reads and `ViewItem::to_json` writes).
#[must_use]
pub fn view_item_shape() -> Value {
    let text = |description: &str| json!({ "type": "string", "maxLength": MAX_TEXT_BYTES, "description": description });
    let kind = |name: &str| json!({ "const": name });
    let item = |name: &str, properties: Value, required: &[&str]| {
        let mut properties = properties;
        properties["kind"] = kind(name);
        let mut required = required.to_vec();
        required.insert(0, "kind");
        json!({ "type": "object", "properties": properties, "required": required })
    };
    json!({
        "oneOf": [
            item("heading", json!({ "text": text("The heading.") }), &["text"]),
            item("label", json!({ "text": text("The line of text.") }), &["text"]),
            item(
                "value",
                json!({ "label": text("Shown on the left."), "value": text("Shown on the right.") }),
                &["label", "value"],
            ),
            item(
                "progress",
                json!({
                    "label": text("The text on the bar (default empty)."),
                    "fraction": { "type": "number", "minimum": 0, "maximum": 1, "description": "0 to 1; clamped." },
                }),
                &["fraction"],
            ),
            item(
                "button",
                json!({
                    "id": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MAX_NAME_BYTES,
                        "description": "The id the click event carries (1-64 bytes).",
                    },
                    "label": text("The text on the button (default: the id)."),
                    "confirm": {"type":"boolean", "default":false},
                }),
                &["id"],
            ),
            item(
                "link",
                json!({
                    "url": {
                        "type": "string",
                        "pattern": "^https?://",
                        "maxLength": MAX_TEXT_BYTES,
                        "description": "An http or https URL; opens in the browser.",
                    },
                    "label": text("The link text (default: the URL)."),
                }),
                &["url"],
            ),
            item("separator", json!({}), &[]),
            item("image",json!({"path":text("Project-relative, or absolute under the project or tool folder."),"width":{"type":"number","exclusiveMinimum":0,"maximum":4096}}), &["path"]),
            item("text_input",json!({"id":view_id_shape(),"label":text("Field label."),"value":text("Current text.")}), &["id","label","value"]),
            item("number_input",json!({"id":view_id_shape(),"label":text("Field label."),"value":{"type":"number"},"min":{"type":"number"},"max":{"type":"number"},"step":{"type":"number","exclusiveMinimum":0}}), &["id","label","value","min","max","step"]),
            item("toggle",json!({"id":view_id_shape(),"label":text("Checkbox label."),"value":{"type":"boolean"}}), &["id","label","value"]),
            item("choice",json!({"id":view_id_shape(),"label":text("Dropdown label."),"value":text("Selected option."),"options":{"type":"array","minItems":1,"maxItems":MAX_VIEW_ITEMS,"uniqueItems":true,"items":text("Option.")}}), &["id","label","options","value"]),
            item("row",json!({"cells":{"type":"array","maxItems":MAX_VIEW_ITEMS-1,"items":text("Cell text.")},"buttons":{"type":"array","maxItems":MAX_VIEW_ITEMS-1,"items":{"type":"object","properties":{"id":view_id_shape(),"label":text("Button label."),"confirm":{"type":"boolean","default":false}},"required":["id"]}}}), &["cells","buttons"]),
        ],
    })
}

/// The param shapes `agent.schema` shows for the Tools methods: `(method, param, JSON Schema)`.
/// Everything the static `ParamSchema::kind` cannot say: enums, ranges, the view items and the
/// free-form `result` and `error` of a reply.
#[must_use]
pub fn param_shapes() -> Vec<(&'static str, &'static str, Value)> {
    vec![
        (
            "editor.tool_status",
            "log_lines",
            json!({ "type": "integer", "minimum": 0, "maximum": LOG_LINES, "default": 50 }),
        ),
        (
            "editor.tool_call",
            "timeout_ms",
            json!({
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_CALL_TIMEOUT.as_secs() * 1000,
                "default": DEFAULT_CALL_TIMEOUT.as_secs() * 1000,
            }),
        ),
        (
            "editor.tool_poll",
            "timeout_ms",
            json!({ "type": "integer", "minimum": 0, "maximum": MAX_POLL_WAIT.as_secs() * 1000, "default": 0 }),
        ),
        (
            "editor.tool_progress",
            "task",
            json!({ "type": "string", "minLength": 1, "maxLength": MAX_NAME_BYTES }),
        ),
        (
            "editor.tool_progress",
            "fraction",
            json!({ "type": ["number", "null"], "minimum": 0, "maximum": 1 }),
        ),
        (
            "editor.tool_progress",
            "state",
            json!({
                "type": "string",
                "enum": ["running", "done", "failed", "cancelled"],
                "default": "running",
            }),
        ),
        (
            "editor.tool_reply",
            "call",
            json!({ "type": "integer", "minimum": 0 }),
        ),
        (
            "editor.tool_change",
            "value",
            json!({"type":["string","number","boolean"]}),
        ),
        // Any JSON value passes through, so the schema constrains nothing (the empty schema).
        ("editor.tool_reply", "result", json!({})),
        (
            "editor.tool_reply",
            "error",
            json!({
                "oneOf": [
                    { "type": "string" },
                    {
                        "type": "object",
                        "properties": {
                            "message": { "type": "string" },
                            "code": { "type": "string", "description": "Your own code; the caller sees it as data.tool_code." },
                        },
                    },
                ],
            }),
        ),
        (
            "editor.tool_set_view",
            "items",
            json!({ "type": "array", "maxItems": MAX_VIEW_ITEMS, "items": view_item_shape() }),
        ),
    ]
}

/// The JSON-RPC error class a tool code answers with.
#[must_use]
pub fn error_class(code: &'static str) -> i64 {
    ToolError::new(code, "").rpc().code
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::host::{TOOL_ALREADY_RUNNING, TOOL_UNKNOWN, TOOL_UNKNOWN_METHOD};
    use crate::tools::manifest::ToolManifest;
    use regia_agent::protocol;
    use regia_agent::scope::AgentCaller;

    fn world() -> World {
        let mut world = World::new();
        world.insert_resource(crate::agent_ext::EditorProject { root: None });
        world.init_resource::<AgentEventLog>();
        world.insert_resource(ToolHost::new());
        world
    }

    fn manifest() -> ToolManifest {
        ToolManifest::parse(
            "format = 1\nid = \"red-rouge\"\n[launch]\nprogram = \"p\"\n[[provides]]\nname = \"pick.list\"\n\
             [[provides]]\nname = \"queue.approve\"\npermission = \"edit_scene\"\n",
        )
        .expect("valid")
    }

    /// Attaches the test tool and makes it the caller of the next handler call.
    fn as_tool(world: &mut World) -> Arc<ToolScope> {
        let scope = world.resource_mut::<ToolHost>().attach_for_test(manifest());
        world.insert_resource(AgentCaller(Arc::clone(&scope)));
        scope
    }

    fn code(error: &RpcError) -> String {
        error
            .data
            .as_ref()
            .and_then(|d| d["code"].as_str())
            .unwrap_or_default()
            .to_string()
    }

    fn deferred() -> (
        DeferredReply,
        crossbeam_channel::Receiver<regia_agent::protocol::Response>,
    ) {
        let (tx, rx) = crossbeam_channel::bounded(1);
        (DeferredReply::new(json!(9), tx), rx)
    }

    #[test]
    fn every_method_is_an_editor_method_with_a_description() {
        let names: Vec<&str> = methods()
            .iter()
            .map(|(m, _)| m.name)
            .chain(deferred_methods().iter().map(|(m, _)| m.name))
            .collect();
        for name in &names {
            assert!(name.starts_with("editor.tool_"), "{name}");
        }
        for base in super::super::host::BASE_METHODS {
            if base.starts_with("editor.") {
                assert!(names.contains(base), "{base} is registered");
            }
        }
        assert!(names.contains(&"editor.tool_call"));
        assert!(names.contains(&"editor.tool_panel"));
    }

    /// The tool-side methods refuse a master-token caller.
    #[test]
    fn tool_side_methods_need_a_tool_caller() {
        let mut world = world();
        let error = tool_progress(&mut world, &json!({ "task": "t" })).expect_err("no caller");
        assert_eq!(code(&error), TOOL_CALLER_REQUIRED);
        let error = tool_set_view(&mut world, &json!({ "items": [] })).expect_err("no caller");
        assert_eq!(code(&error), TOOL_CALLER_REQUIRED);
        let error = tool_reply(&mut world, &json!({ "call": 1, "result": {} })).expect_err("no caller");
        assert_eq!(code(&error), TOOL_CALLER_REQUIRED);
        let (reply, _) = deferred();
        let error = tool_poll(&mut world, &json!({}), reply).expect_err("no caller");
        assert_eq!(code(&error), TOOL_CALLER_REQUIRED);
    }

    /// The whole loop through the handlers: an agent calls a provided method, the tool polls it,
    /// replies with an error carrying its own code, and the agent gets `tool_error`.
    #[test]
    fn a_call_round_trips_through_the_handlers() {
        let mut world = world();
        let scope = as_tool(&mut world);
        world.remove_resource::<AgentCaller>();

        let (agent_reply, agent_rx) = deferred();
        tool_call(
            &mut world,
            &json!({ "tool": "red-rouge", "method": "pick.list", "params": { "n": 2 } }),
            agent_reply,
        )
        .expect("queued");

        world.insert_resource(AgentCaller(Arc::clone(&scope)));
        let (poll_reply, poll_rx) = deferred();
        tool_poll(&mut world, &json!({}), poll_reply).expect("polled");
        let events = poll_rx.try_recv().expect("answered").result.expect("result");
        let call = events["events"][0]["call"].as_u64().expect("call id");
        assert_eq!(events["events"][0]["params"], json!({ "n": 2 }));
        tool_reply(
            &mut world,
            &json!({ "call": call, "error": { "message": "no scenes yet", "code": "empty" } }),
        )
        .expect("delivered");
        let error = agent_rx.try_recv().expect("agent answered").error.expect("error");
        assert_eq!(code(&error), TOOL_ERROR);
        assert!(error.message.contains("no scenes yet"), "{}", error.message);
        assert_eq!(error.data.expect("data")["tool_code"], "empty");

        let bad = tool_reply(&mut world, &json!({ "call": call })).expect_err("neither");
        assert_eq!(code(&bad), "F0002");
    }

    /// A provided method's declared permission is checked against the project profile, and a
    /// tool calling another tool also needs it in its own scope.
    #[test]
    fn calls_check_the_declared_permission() {
        let mut world = world();
        let scope = as_tool(&mut world);
        world.remove_resource::<AgentCaller>();
        world.insert_resource(AgentPermissions {
            config: regia_agent::AgentConfig::fail_closed(),
            source: None,
        });
        let (reply, _) = deferred();
        let error = tool_call(
            &mut world,
            &json!({ "tool": "red-rouge", "method": "queue.approve" }),
            reply,
        )
        .expect_err("read only");
        assert_eq!(code(&error), "F0012");
        world.insert_resource(AgentPermissions::default());
        world.insert_resource(AgentCaller(scope));
        let (reply, _) = deferred();
        let error = tool_call(
            &mut world,
            &json!({ "tool": "red-rouge", "method": "queue.approve" }),
            reply,
        )
        .expect_err("the calling tool's scope has no edit_scene");
        assert_eq!(code(&error), regia_agent::scope::TOOL_SCOPE_DENIED);
        let (reply, _) = deferred();
        let error = tool_call(
            &mut world,
            &json!({ "tool": "red-rouge", "method": "nope" }),
            reply,
        )
        .expect_err("undeclared");
        assert_eq!(code(&error), TOOL_UNKNOWN_METHOD);
        let (reply, _) = deferred();
        let error = tool_call(
            &mut world,
            &json!({ "tool": "red-rouge", "method": "pick.list", "timeout_ms": 700_000 }),
            reply,
        )
        .expect_err("too long");
        assert_eq!(code(&error), "F0002");
    }

    /// Progress lands in the host and in `events.read` as `tool_progress`; the view is replaced
    /// and an agent presses its button.
    #[test]
    fn headless_tool_confirmations_wait_for_explicit_approval() {
        let mut world = world();
        world.insert_resource(crate::headless::HeadlessEditor::default());
        let mut permissions = AgentPermissions::default();
        permissions.config.permissions.insert("tools".into());
        permissions.config.permissions.remove("edit_scene");
        world.insert_resource(permissions);
        let scope = as_tool(&mut world);
        let tool = scope.tool.clone();
        tool_set_view(
            &mut world,
            &json!({"items":[{"kind":"button","id":"remove","confirm":true}]}),
        )
        .expect("view");
        world.remove_resource::<AgentCaller>();
        let pending = tool_click(&mut world, &json!({"tool":tool,"item":"remove"})).expect("dialog");
        crate::extension::ui_kit::sync(&mut world);
        assert!(crate::extension::ui_kit::dialog_open(
            &world,
            pending["dialog"].as_str().expect("dialog id")
        ));
        assert_eq!(
            world
                .resource::<ToolHost>()
                .runtime(&tool)
                .expect("runtime")
                .queued(),
            0
        );
        tool_confirm(&mut world, &json!({"tool":tool,"item":"remove","accept":true}))
            .expect("explicit approval");
        crate::extension::ui_kit::sync(&mut world);
        assert_eq!(
            world
                .resource::<ToolHost>()
                .runtime(&tool)
                .expect("runtime")
                .queued(),
            1
        );
    }

    #[test]
    fn generic_dialog_answer_cannot_bypass_the_tools_permission() {
        let mut world = world();
        let scope = as_tool(&mut world);
        let tool = scope.tool.clone();
        tool_set_view(
            &mut world,
            &json!({"items":[{"kind":"button","id":"remove","confirm":true}]}),
        )
        .expect("view");
        world.remove_resource::<AgentCaller>();
        let pending = tool_click(&mut world, &json!({"tool":tool,"item":"remove"})).expect("dialog");
        let answer = crate::extension::ui_kit::methods()
            .into_iter()
            .find(|(method, _)| method.name == "editor.dialog_answer")
            .expect("method")
            .1;
        let error = answer(&mut world, &json!({"id":pending["dialog"],"answer":"yes"}))
            .expect_err("tools is required even through the generic dialog API");
        assert_eq!(code(&error), "F0012");
        assert_eq!(
            world
                .resource::<ToolHost>()
                .runtime(&tool)
                .expect("runtime")
                .queued(),
            0
        );
        let mut permissions = AgentPermissions::default();
        permissions.config.permissions.insert("tools".into());
        world.insert_resource(permissions);
        let scope = ToolScope::new(
            "viewer",
            [Permission::Read, Permission::EditScene],
            vec!["editor.dialog_answer".to_owned()],
        );
        world.insert_resource(AgentCaller(Arc::new(scope)));
        let error = answer(&mut world, &json!({"id":pending["dialog"],"answer":"yes"}))
            .expect_err("scoped caller cannot gain tools through a dialog");
        assert_eq!(code(&error), regia_agent::scope::TOOL_SCOPE_DENIED);
        world.remove_resource::<AgentCaller>();
        world
            .resource_mut::<AgentPermissions>()
            .config
            .permissions
            .remove("edit_scene");
        tool_confirm(&mut world, &json!({"tool":tool,"item":"remove","accept":true}))
            .expect("tools-only confirmation");
        crate::extension::ui_kit::sync(&mut world);
        assert_eq!(
            world
                .resource::<ToolHost>()
                .runtime(&tool)
                .expect("runtime")
                .queued(),
            1
        );
    }

    #[test]
    fn tool_confirmation_does_not_answer_an_ordinary_extension_dialog() {
        let mut world = world();
        let mut permissions = AgentPermissions::default();
        permissions.config.permissions.clear();
        permissions.config.permissions.insert("read".into());
        permissions.config.permissions.insert("tools".into());
        world.insert_resource(permissions);
        crate::extension::ui_kit::confirm(
            &mut world,
            crate::extension::ui_kit::ConfirmRequest::yes_no(
                "tool.example.remove",
                "Ordinary form",
                "Proceed?",
                false,
            ),
            |_, _| panic!("ordinary dialog must remain unanswered"),
        )
        .expect("dialog");
        assert!(
            tool_confirm(
                &mut world,
                &json!({"tool":"example","item":"remove","accept":true})
            )
            .is_err()
        );
        assert!(crate::extension::ui_kit::dialog_open(
            &world,
            "tool.example.remove"
        ));
    }

    #[test]
    fn confirmation_dialog_cancels_accepts_and_refuses_a_stale_view() {
        let mut world = world();
        let mut permissions = AgentPermissions::default();
        permissions.config.permissions.insert("tools".into());
        world.insert_resource(permissions);
        let scope = as_tool(&mut world);
        let tool = scope.tool.clone();
        let view = json!({"items":[{"kind":"button","id":"remove","label":"Remove","confirm":true}]});
        tool_set_view(&mut world, &view).expect("view");
        world.remove_resource::<AgentCaller>();
        let answer_dialog = |world: &mut World, dialog: &Value, answer: &str| {
            let handler = crate::extension::ui_kit::methods()
                .into_iter()
                .find(|(schema, _)| schema.name == "editor.dialog_answer")
                .expect("dialog method")
                .1;
            handler(world, &json!({"id":dialog,"answer":answer})).expect("answer");
            crate::extension::ui_kit::sync(world);
        };
        let pending = tool_click(&mut world, &json!({"tool":tool,"item":"remove"})).expect("dialog");
        assert_eq!(pending["queued"], false);
        assert_eq!(
            world
                .resource::<ToolHost>()
                .runtime(&tool)
                .expect("runtime")
                .queued(),
            0
        );
        answer_dialog(&mut world, &pending["dialog"], "no");
        assert_eq!(
            world
                .resource::<ToolHost>()
                .runtime(&tool)
                .expect("runtime")
                .queued(),
            0
        );
        let pending = tool_click(&mut world, &json!({"tool":tool,"item":"remove"})).expect("dialog");
        answer_dialog(&mut world, &pending["dialog"], "yes");
        assert_eq!(
            world
                .resource::<ToolHost>()
                .runtime(&tool)
                .expect("runtime")
                .queued(),
            1
        );
        let pending = tool_click(&mut world, &json!({"tool":tool,"item":"remove"})).expect("dialog");
        world
            .resource_mut::<ToolHost>()
            .set_view(&scope, vec![])
            .expect("replace");
        answer_dialog(&mut world, &pending["dialog"], "yes");
        assert_eq!(
            world
                .resource::<ToolHost>()
                .runtime(&tool)
                .expect("runtime")
                .queued(),
            1
        );
    }

    #[test]
    fn unknown_items_still_count_toward_the_input_limit() {
        let mut world = world();
        let _scope = as_tool(&mut world);
        assert!(
            tool_set_view(
                &mut world,
                &json!({"items":vec![json!({"kind":"future"});MAX_VIEW_ITEMS+1]})
            )
            .is_err()
        );
    }

    #[test]
    fn unknown_view_kind_is_skipped_with_one_log_line() {
        let mut world = world();
        let scope = as_tool(&mut world);
        let tool = scope.tool.clone();
        let answer = tool_set_view(
            &mut world,
            &json!({"items":[
                {"kind":"label", "text":"Visible"},
                {"kind":"future_widget"},
                {"kind":"future_widget"},
                {"kind":"separator"}
            ]}),
        )
        .expect("newer tool remains usable");
        assert_eq!(answer["items"], 2);
        let runtime = world.resource::<ToolHost>().runtime(&tool).expect("runtime");
        let lines = runtime.log_tail(200);
        assert_eq!(
            lines.iter().filter(|line| line.contains("future_widget")).count(),
            1
        );
    }

    #[test]
    fn progress_view_and_click() {
        let mut world = world();
        let _scope = as_tool(&mut world);
        let record = tool_progress(
            &mut world,
            &json!({ "task": "upload", "label": "Upload", "fraction": 0.5, "message": "3 of 6" }),
        )
        .expect("stored");
        assert_eq!(record["state"], "running");
        assert_eq!(record["tool"], "red-rouge");
        let events = world.resource::<AgentEventLog>().records_snapshot(8);
        let last = events.last().expect("recorded");
        assert_eq!(last.kind, PROGRESS_EVENT);
        assert_eq!(last.data["task"], "upload");
        let error =
            tool_progress(&mut world, &json!({ "task": "upload", "state": "paused" })).expect_err("bad");
        assert_eq!(code(&error), "F0002");

        let out = tool_set_view(
            &mut world,
            &json!({ "items": [
                { "kind": "heading", "text": "Review queue" },
                { "kind": "button", "id": "approve", "label": "Approve" },
            ] }),
        )
        .expect("set");
        assert_eq!(out["items"], 2);
        let error =
            tool_set_view(&mut world, &json!({ "items": [{ "kind": "label" }] })).expect_err("bad item");
        assert!(error.message.contains("items[0]"), "{}", error.message);

        world.remove_resource::<AgentCaller>();
        tool_click(&mut world, &json!({ "tool": "red-rouge", "item": "approve" })).expect("clicked");
        let status = tool_status(&mut world, &json!({ "tool": "red-rouge" })).expect("status");
        assert_eq!(status["status"], "running");
        assert_eq!(status["queued"], 1);
        assert_eq!(status["tasks"][0]["label"], "Upload");
        assert_eq!(status["view"][1]["id"], "approve");
        assert_eq!(status["connected"], true);
        // After the stop `exited` must not read `connected: true` (ADR-1965). Stopping keeps the
        // token (the tool may answer its shutdown); exited does not.
        tool_stop(&mut world, &json!({ "tool": "red-rouge" })).expect("stops");
        let status = tool_status(&mut world, &json!({ "tool": "red-rouge" })).expect("status");
        assert_eq!(status["status"], "stopping");
        assert_eq!(status["connected"], true, "{status}");
        world
            .resource_mut::<ToolHost>()
            .exit_for_test("red-rouge", Some(0));
        let status = tool_status(&mut world, &json!({ "tool": "red-rouge" })).expect("status");
        assert_eq!(status["status"], "exited");
        assert_eq!(status["exit_code"], 0);
        assert_eq!(status["connected"], false, "{status}");
    }

    #[test]
    fn panel_list_and_methods() {
        let mut world = world();
        let _scope = as_tool(&mut world);
        world.remove_resource::<AgentCaller>();
        let out = tool_panel(&mut world, &json!({ "tool": "red-rouge" })).expect("focused");
        assert_eq!(out["selected"], "red-rouge");
        assert!(world.resource::<ToolHost>().focus_panel);
        let error = tool_panel(&mut world, &json!({ "tool": "ghost" })).expect_err("unknown");
        assert_eq!(code(&error), TOOL_UNKNOWN);
        let methods = tool_methods(&mut world, &json!({ "tool": "red-rouge" })).expect("methods");
        let names: Vec<&str> = methods["methods"]
            .as_array()
            .expect("array")
            .iter()
            .filter_map(|m| m["name"].as_str())
            .collect();
        assert_eq!(names, ["pick.list", "queue.approve"]);
        assert_eq!(methods["methods"][1]["permission"], "edit_scene");
        let error = tool_status(&mut world, &json!({ "tool": "ghost" })).expect_err("unknown");
        assert_eq!(code(&error), TOOL_UNKNOWN);
        let error = tool_launch(&mut world, &json!({ "tool": "red-rouge" })).expect_err("running");
        assert_eq!(code(&error), TOOL_ALREADY_RUNNING);
        let stopped = tool_stop(&mut world, &json!({ "tool": "red-rouge" })).expect("stops");
        assert_eq!(stopped["status"], "stopping");
    }

    /// `editor.tool_health` reports the manifest's crash settings, then the crash: reason,
    /// last log lines, no restart under the default policy; `tool_status` carries the reason
    /// under `failure`.
    #[test]
    fn health_reports_a_missed_heartbeat() {
        let mut world = world();
        let manifest = ToolManifest::parse(
            "format = 2\nid = \"beat\"\n[launch]\nprogram = \"p\"\nheartbeat_secs = 5\n\
             limits = { memory_mb = 512 }\n",
        )
        .expect("valid");
        world.resource_mut::<ToolHost>().attach_for_test(manifest);
        let health = tool_health(&mut world, &json!({ "tool": "beat" })).expect("health");
        let beat = &health["tools"][0];
        assert_eq!(beat["status"], "running");
        assert_eq!(beat["restart"], "never");
        assert_eq!(beat["heartbeat_secs"], 5);
        assert_eq!(beat["limits"]["memory_mb"], 512);
        assert_eq!(
            beat["limits"]["enforced"], false,
            "an attached tool has no process"
        );
        assert!(beat["last_crash"].is_null());

        let t0 = Instant::now();
        {
            let mut host = world.resource_mut::<ToolHost>();
            host.tick(t0);
            host.tick(t0 + Duration::from_secs(5));
        }
        let health = tool_health(&mut world, &json!({})).expect("health");
        let tools = health["tools"].as_array().expect("tools");
        let beat = tools.iter().find(|t| t["tool"] == "beat").expect("listed");
        assert_eq!(beat["status"], "crashed");
        assert_eq!(beat["reason"], "no heartbeat for 5 s");
        assert_eq!(beat["last_crash"]["reason"], "no heartbeat for 5 s");
        assert_eq!(beat["last_crash"]["launch"], 1);
        assert_eq!(beat["last_crash"]["gave_up"], false);
        assert!(beat["restart_in_ms"].is_null());
        let log = beat["last_crash"]["log"].as_array().expect("log");
        assert!(
            log.iter()
                .any(|l| l.as_str().is_some_and(|l| l.contains("restart is off"))),
            "{log:?}"
        );
        let status = tool_status(&mut world, &json!({ "tool": "beat" })).expect("status");
        assert_eq!(status["status"], "crashed");
        assert_eq!(status["failure"], "no heartbeat for 5 s");
        let error = tool_health(&mut world, &json!({ "tool": "ghost" })).expect_err("unknown");
        assert_eq!(code(&error), TOOL_UNKNOWN);
    }

    #[test]
    fn error_classes_follow_the_codes() {
        assert_eq!(error_class(TOOL_UNKNOWN), protocol::NOT_FOUND);
        assert_eq!(error_class(TOOL_ERROR), protocol::INTERNAL_ERROR);
    }

    fn write_tool(root: &std::path::Path, id: &str, permissions: &str) {
        let tools = regia_core::brand::project_state_dir(root).join("tools");
        std::fs::create_dir_all(&tools).expect("tools dir");
        let program = std::env::current_exe().expect("test binary");
        let text = format!(
            "format = 1\nid = {id:?}\n[launch]\nprogram = {:?}\nargs = [\"--help\"]\n\
             [scope]\npermissions = [{permissions}]\nmethods = [\"scene.query_*\"]\n",
            program.display().to_string()
        );
        std::fs::write(tools.join(format!("{id}.tool.toml")), text).expect("manifest");
    }

    /// Headless and agent launches refuse a missing grant and never open a dialog.
    #[test]
    fn a_headless_launch_refuses_a_missing_grant_without_a_dialog() {
        let root = regia_test_utils::unique_temp_dir("grant-headless");
        write_tool(&root, "wide", "\"edit_scene\"");
        let mut world = world();
        world.resource_mut::<crate::agent_ext::EditorProject>().root = Some(root.clone());
        world.insert_resource(crate::headless::HeadlessEditor::default());
        let missing = launch_tool(&mut world, "wide").expect_err("agent launch");
        assert_eq!(missing.code, crate::tools::grants::TOOL_GRANT_REQUIRED);
        assert!(missing.message.contains("Change the open scene."));
        assert!(world.resource::<ToolHost>().pending_grant.is_none());
        assert_ne!(
            world.resource::<ToolHost>().status("wide"),
            crate::tools::host::ToolStatus::Running
        );
        let person = launch_tool_for_person(&mut world, "wide").expect_err("headless panel path");
        assert_eq!(person.code, crate::tools::grants::TOOL_GRANT_REQUIRED);
        assert!(
            world.resource::<ToolHost>().pending_grant.is_none(),
            "a headless editor does not wait on a dialog"
        );
        let grant = regia_core::brand::project_state_dir(&root).join("tool-grants.toml");
        assert!(!grant.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A launched tool cannot record a grant, including one whose token has `edit_scene`.
    #[test]
    fn a_scoped_tool_cannot_record_a_grant() {
        let root = regia_test_utils::unique_temp_dir("grant-caller");
        std::fs::create_dir_all(&root).expect("project");
        let mut world = world();
        world.resource_mut::<crate::agent_ext::EditorProject>().root = Some(root.clone());
        let manifest = ToolManifest::parse(
            "format = 1\nid = \"wide\"\n[launch]\nprogram = \"p\"\n[scope]\npermissions = [\"edit_scene\"]\n",
        )
        .expect("manifest");
        let scope = world.resource_mut::<ToolHost>().attach_for_test(manifest);
        assert!(scope.allows_permission(regia_agent::schema::Permission::EditScene));
        world.insert_resource(AgentCaller(scope));
        let error =
            tool_grant(&mut world, &json!({ "tool": "wide", "allow": true })).expect_err("tool caller");
        assert_eq!(code(&error), crate::tools::grants::TOOL_GRANT_CALLER);
        assert_eq!(
            error_class(crate::tools::grants::TOOL_GRANT_CALLER),
            protocol::PERMISSION_DENIED
        );
        let grant = regia_core::brand::project_state_dir(&root).join("tool-grants.toml");
        assert!(!grant.exists(), "the refusal writes nothing");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `editor.tool_grant` stores the ask, `editor.tool_grants` reads it, and a read-only tool stores nothing.
    #[test]
    fn editor_tool_grant_stores_a_yes_and_editor_tool_grants_reads_it() {
        let root = regia_test_utils::unique_temp_dir("grant-method");
        write_tool(&root, "wide", "\"edit_scene\"");
        write_tool(&root, "look", "\"read\"");
        let mut world = world();
        world.resource_mut::<crate::agent_ext::EditorProject>().root = Some(root.clone());
        let readonly = tool_grant(&mut world, &json!({ "tool": "look", "allow": true })).expect("read-only");
        assert_eq!(readonly["stored"], false);
        assert_eq!(readonly["read_only"], true);
        let grant_path = regia_core::brand::project_state_dir(&root).join("tool-grants.toml");
        assert!(!grant_path.exists(), "a read-only ask writes no file");
        let stored = tool_grant(&mut world, &json!({ "tool": "wide", "allow": true })).expect("yes");
        assert_eq!(stored["stored"], true);
        assert_eq!(stored["read_only"], false);
        assert_eq!(stored["allow"], true);
        let listed = tool_grants(&mut world, &json!({ "tool": "wide" })).expect("list");
        assert_eq!(listed["grants"][0]["id"], "wide");
        assert_eq!(listed["grants"][0]["allow"], true);
        assert!(
            listed["grants"][0]["permissions"]
                .as_array()
                .expect("permissions")
                .iter()
                .any(|name| name == "edit_scene")
        );
        assert!(
            listed["grants"][0]["methods"]
                .as_array()
                .expect("methods")
                .iter()
                .any(|pattern| pattern == "scene.query_*")
        );
        launch_tool(&mut world, "wide").expect("the stored yes launches");
        assert_eq!(
            world.resource::<ToolHost>().status("wide"),
            crate::tools::host::ToolStatus::Running
        );
        assert!(world.resource::<ToolHost>().pending_grant.is_none());
        world
            .resource_mut::<ToolHost>()
            .stop("wide", true, Instant::now())
            .expect("stop");
        world.resource_mut::<ToolHost>().wait_exit_for_test("wide");
        assert!(regia_agent::guide_mentions("editor.tool_grant"));
        assert!(regia_agent::guide_mentions("editor.tool_grants"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
