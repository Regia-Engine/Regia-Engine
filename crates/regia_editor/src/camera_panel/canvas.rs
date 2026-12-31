// SPDX-License-Identifier: MPL-2.0
//! Shared camera canvas, guarded agent commands and global document history.

use std::collections::BTreeMap;

use egui_snarl::ui::{PinInfo, SnarlStyle, SnarlViewer, SnarlWidget};
use egui_snarl::{InPin, NodeId, OutPin, Snarl};
use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_framework::camera::asset::{CameraAsset, Node, VarValue};
use regia_framework::camera::driver::CameraAssets;
use serde_json::{Value, json};

use super::canvas_model::{CanvasView, Card, Path, Session, TransitionKey, ViewState, move_subtree};
use super::{CameraPanel, CameraTab, camera_graph, edit, reason_error};
use crate::command::{EditorCommand, UndoStack};
use crate::graph_kit::clipboard as clip;
use crate::viewport_agent::Handler;

#[derive(Resource, Default)]
struct Canvases(BTreeMap<String, Session>);

#[derive(Resource, Default)]
struct PendingViews(BTreeMap<String, ViewState>);

fn bad(message: impl Into<String>) -> RpcError {
    reason_error("camera_canvas_bad_value", message)
}

fn observed_visible(world: &World) -> Option<bool> {
    world
        .get_resource::<crate::editor_layout::LayoutObservation>()
        .map(|layout| {
            layout
                .panel_regions
                .contains_key(crate::shell::Panel::Cameras.id())
        })
}

fn window_serial(world: &World) -> Option<u64> {
    world
        .get_resource::<crate::os_windows::OsWindowStatus>()?
        .window_of(crate::shell::Panel::Cameras)
        .filter(|window| window.os_window)
        .map(|window| window.serial)
}

fn with_session<T>(
    world: &mut World,
    params: &Value,
    guarded: bool,
    f: impl FnOnce(&mut CameraPanel, &mut Session, &mut World, &str) -> Result<T, RpcError>,
) -> Result<T, RpcError> {
    super::with_panel(world, |panel, world| {
        super::ensure_registry(world);
        if let Some(asset) = params.get("asset")
            && asset
                .as_str()
                .is_none_or(|name| name.is_empty() || name.len() > 256)
        {
            return Err(bad(tr!(
                "ed-camera-panel-canvas-error-asset-name",
                "asset must be a nonempty name of at most 256 bytes."
            )));
        }
        let name = super::asset_name(panel, params)?;
        super::require_asset(world, &name)?;
        let assets = world.resource::<CameraAssets>();
        let asset = assets
            .working(&name)
            .cloned()
            .ok_or_else(|| reason_error("camera_unknown_asset", &name))?;
        let active_revision = assets.revision(&name);
        let external = panel.docs.get(&name).is_some_and(|doc| doc.last != asset);
        super::sync_doc(panel, world, &name);
        let mut store = world.remove_resource::<Canvases>().unwrap_or_default();
        let state = store
            .0
            .entry(name.clone())
            .or_insert_with(|| Session::new(asset.clone(), active_revision));
        state.sync(&asset, active_revision);
        if panel.source != super::LiveSource::Play || !super::play_running(world) {
            state.preview.entity = None;
        }
        if observed_visible(world) == Some(false) {
            state.ready = false;
            state.rect = None;
            state.rects.clear();
            state.preview.running = false;
        }
        let window = window_serial(world);
        if state.window != window {
            state.ready = false;
            state.rect = None;
            state.rects.clear();
            state.canvas_view = None;
            state.window = window;
        }
        if external {
            state.positions.clear();
            state.collapsed.clear();
            state.rig_views.clear();
            state.invalidate();
        }
        if guarded
            && (params["session"].as_str() != Some(state.token.as_str())
                || params["revision"].as_u64() != Some(state.revision))
        {
            let mut error = reason_error(
                "camera_canvas_stale_revision",
                tr!(
                    "ed-camera-panel-canvas-error-stale-revision",
                    "Refresh the canvas session and revision before retrying."
                ),
            );
            if let Some(data) = error.data.as_mut() {
                data["session"] = json!(state.token);
                data["revision"] = json!(state.revision);
            }
            world.insert_resource(store);
            return Err(error);
        }
        let result = f(panel, state, world, &name);
        if let Some(mut pending) = world.get_resource_mut::<PendingViews>()
            && let Some(view) = pending.0.remove(&name)
        {
            state.restore_view(&view);
        }
        world.insert_resource(store);
        result
    })
}

fn strict(params: &Value, fields: &[&str]) -> Result<(), RpcError> {
    let object = params.as_object().ok_or_else(|| {
        bad(tr!(
            "ed-camera-panel-canvas-error-expected-an-object",
            "Expected an object."
        ))
    })?;
    for key in object.keys() {
        if !["asset", "session", "revision", "op"].contains(&key.as_str()) && !fields.contains(&key.as_str())
        {
            return Err(bad(tr!(
                "ed-camera-panel-canvas-unknown-field",
                "Unknown field: { $field }",
                field = key.as_str()
            )));
        }
    }
    Ok(())
}

fn path(params: &Value, field: &str) -> Result<Path, RpcError> {
    let items = params[field]
        .as_array()
        .filter(|items| items.len() <= 64)
        .ok_or_else(|| {
            bad(tr!(
                "ed-camera-panel-canvas-path-limit",
                "{ $field } must be a path of at most 64 indices.",
                field = field
            ))
        })?;
    items
        .iter()
        .map(|item| {
            item.as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|n| *n <= 1_000_000)
                .ok_or_else(|| {
                    bad(tr!(
                        "ed-camera-panel-canvas-error-path-index",
                        "Path indices must be bounded nonnegative integers."
                    ))
                })
        })
        .collect()
}

fn bounded_name<'a>(params: &'a Value, field: &str) -> Result<&'a str, RpcError> {
    params[field]
        .as_str()
        .filter(|name| !name.is_empty() && name.len() <= 256)
        .ok_or_else(|| {
            bad(tr!(
                "ed-camera-panel-canvas-error-name",
                "{ $field } must be a nonempty name of at most 256 bytes.",
                field = field
            ))
        })
}

fn rig_name<'a>(params: &'a Value, state: &'a Session) -> Result<&'a str, RpcError> {
    let name = params
        .get("rig")
        .map_or(Some(state.rig.as_str()), Value::as_str)
        .ok_or_else(|| {
            bad(tr!(
                "ed-camera-panel-canvas-error-rig-must-be-a-string",
                "rig must be a string."
            ))
        })?;
    if state.last.rig(name).is_none() {
        return Err(reason_error("camera_unknown_rig", name));
    }
    Ok(name)
}

fn node_path(params: &Value, state: &Session, rig: &str) -> Result<Path, RpcError> {
    let path = path(params, "path")?;
    if state
        .last
        .rig(rig)
        .and_then(|rig| camera_graph::node_at(rig, &path))
        .is_none()
    {
        return Err(reason_error(
            "camera_panel_unknown_node",
            tr!(
                "ed-camera-panel-canvas-error-the-node-path-does-not-exist",
                "The node path does not exist."
            ),
        ));
    }
    Ok(path)
}

fn sync(state: &mut Session, world: &World, name: &str) {
    if let Some(assets) = world.get_resource::<CameraAssets>()
        && let Some(asset) = assets.working(name)
    {
        state.sync(asset, assets.revision(name));
    }
}

fn selected_path(panel: &CameraPanel, state: &Session) -> Value {
    panel
        .selected_node
        .as_ref()
        .filter(|(r, _)| state.last.rigs.get(*r).is_some_and(|rig| rig.name == state.rig))
        .map_or(Value::Null, |(_, path)| json!(path))
}

fn matching_live<'a>(panel: &'a CameraPanel, state: &Session, name: &str) -> Option<&'a Value> {
    panel.live.as_ref().filter(|live| {
        panel.source == super::LiveSource::Play
            && panel.play_framework
            && live["asset"] == name
            && live["entity"].as_u64() == state.preview.entity
    })
}

fn snapshot(panel: &CameraPanel, state: &mut Session, name: &str) -> Value {
    state.project();
    let graph = camera_graph::rig_graph(&state.last);
    let issues = state.last.validate(&|_| true);
    let nodes: Vec<Value> = graph.rigs.iter().find(|rig| rig.name == state.rig).into_iter().flat_map(|rig| &rig.nodes).map(|node| {
        let typed = state.last.rig(&state.rig).and_then(|rig| camera_graph::node_at(rig, &node.path));
        let form = typed.and_then(|node| edit::node_form(node).ok());
        let issue_path = node.path.iter().map(usize::to_string).collect::<Vec<_>>().join("/");
        let position = state.positions.get(&node.path).map(|point| [point.x, point.y]);
        json!({ "rig": state.rig, "path": node.path, "parent": &node.path[..node.path.len().saturating_sub(1)],
            "index": node.index, "kind": form.as_ref().map(|form| form.kind.as_str()),
            "position": position, "rect": state.rects.get(&node.path).map(rect_json),
            "collapsed": state.collapsed.contains(&node.path), "form": form.map(|f| super::form_json(&f)),
            "issues": issues.iter().filter(|issue| issue.rig.as_deref() == Some(state.rig.as_str()) && issue.node.as_deref() == Some(issue_path.as_str())).map(super::issue_json).collect::<Vec<_>>(), "disabled": node.switched_off })
    }).collect();
    let live = matching_live(panel, state, name);
    json!({ "asset": name, "session": state.token, "revision": state.revision,
        "rig": state.rig, "selected_path": selected_path(panel, state), "nodes": nodes,
        "links": state.projection.as_ref().map(|p| &p.links),
        "view": { "ready": state.ready, "rect": state.rect.map(|r| rect_json(&r)), "window": state.window,
            "pixels_per_point": state.pixels_per_point, "frame_epoch": state.keys.frame_epoch, "layout_generation": state.generation },
        "preview": state.preview.json(state.revision, live),
        "counters": { "projection_rebuilds": state.rebuilds, "committed_edits": state.edits, "evaluation_steps": state.preview.steps } })
}

fn rect_json(rect: &egui::Rect) -> [f32; 4] {
    [rect.min.x, rect.min.y, rect.width(), rect.height()]
}

fn get(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if params
        .as_object()
        .is_none_or(|p| p.keys().any(|key| key != "asset"))
    {
        return Err(bad(tr!(
            "ed-camera-panel-canvas-error-get-fields",
            "camera_canvas_get accepts only asset."
        )));
    }
    with_session(world, params, false, |panel, state, _, name| {
        Ok(snapshot(panel, state, name))
    })
}

type NodeKey = (usize, Path);

struct HistoryView {
    before: ViewState,
    after: ViewState,
    selected_before: Option<NodeKey>,
    selected_after: Option<NodeKey>,
}

struct AssetEdit {
    asset: String,
    before: CameraAsset,
    after: CameraAsset,
    label: String,
    merge: Option<String>,
    document: String,
    view: Option<HistoryView>,
}

impl AssetEdit {
    fn set(&self, world: &mut World, expected: &CameraAsset, value: &CameraAsset) -> bool {
        if world
            .get_resource::<CameraPanel>()
            .and_then(|panel| panel.docs.get(&self.asset))
            .is_none_or(|doc| doc.document() != self.document || doc.last != *expected)
        {
            return false;
        }
        let Some(mut assets) = world.get_resource_mut::<CameraAssets>() else {
            return false;
        };
        if assets.working(&self.asset) != Some(expected) {
            return false;
        }
        assets.edit(&self.asset, |asset| asset.clone_from(value));
        let active_revision = assets.revision(&self.asset);
        if let Some(mut store) = world.get_resource_mut::<Canvases>()
            && let Some(state) = store.0.get_mut(&self.asset)
        {
            state.sync(value, active_revision);
        }
        if let Some(mut panel) = world.get_resource_mut::<CameraPanel>() {
            if let Some(doc) = panel.docs.get_mut(&self.asset) {
                doc.last.clone_from(value);
            }
            panel.selected_node = None;
        }
        true
    }
    fn restore(&self, world: &mut World, after: bool) {
        if world
            .get_resource::<CameraPanel>()
            .and_then(|panel| panel.docs.get(&self.asset))
            .is_none_or(|doc| doc.document() != self.document)
        {
            return;
        }
        if let Some(view) = &self.view {
            if !world.contains_resource::<Canvases>() {
                world.get_resource_or_insert_with(PendingViews::default).0.insert(
                    self.asset.clone(),
                    if after {
                        view.after.clone()
                    } else {
                        view.before.clone()
                    },
                );
            }
            if let Some(mut store) = world.get_resource_mut::<Canvases>()
                && let Some(state) = store.0.get_mut(&self.asset)
            {
                state.restore_view(if after { &view.after } else { &view.before });
            }
            if let Some(mut panel) = world.get_resource_mut::<CameraPanel>() {
                panel.selected_node = if after {
                    view.selected_after.clone()
                } else {
                    view.selected_before.clone()
                };
            }
        }
    }
}

impl EditorCommand for AssetEdit {
    fn changes_nothing(&self) -> bool {
        self.before == self.after
    }

    fn scopes(&self) -> Vec<crate::command::HistoryScope> {
        vec![crate::command::HistoryScope::path(
            crate::command::scope::CAMERA,
            &self.asset,
        )]
    }
    fn touched(&self) -> Vec<crate::command::CommandTouch> {
        vec![crate::command::CommandTouch::asset(&self.document, None)]
    }
    fn apply(&mut self, world: &mut World) {
        if self.set(world, &self.before, &self.after) {
            self.restore(world, true);
        }
    }
    fn revert(&mut self, world: &mut World) {
        if self.set(world, &self.after, &self.before) {
            self.restore(world, false);
        }
    }
    fn description(&self) -> String {
        format!("{}: {}", self.asset, self.label)
    }
    fn changes_level_state(&self) -> bool {
        false
    }
    fn merge(&mut self, next: &dyn EditorCommand) -> bool {
        let Some(next) = crate::command::downcast_to::<Self>(next) else {
            return false;
        };
        if self.merge.is_some()
            && self.merge == next.merge
            && self.asset == next.asset
            && self.document == next.document
            && self.after == next.before
        {
            self.after.clone_from(&next.after);
            true
        } else {
            false
        }
    }
}

pub(super) fn commit(
    panel: &mut CameraPanel,
    world: &mut World,
    name: &str,
    label: &str,
    merge: Option<String>,
    before: CameraAsset,
    after: CameraAsset,
) -> Result<(), RpcError> {
    commit_with_view(panel, world, name, label, merge, (before, after), None)
}

#[derive(Resource)]
struct DetachedView {
    asset: String,
    view: ViewState,
}

pub(super) enum NodeEdit {
    Insert {
        rig: String,
        parent: Path,
        index: Option<usize>,
    },
    Remove {
        rig: String,
        path: Path,
    },
    Duplicate {
        rig: String,
        path: Path,
    },
    Move {
        rig: String,
        path: Path,
        to: usize,
    },
}

pub(super) fn commit_node(
    panel: &mut CameraPanel,
    world: &mut World,
    name: &str,
    label: &str,
    assets: (CameraAsset, CameraAsset),
    change: NodeEdit,
) -> Result<(), RpcError> {
    let before_view = world
        .get_resource::<Canvases>()
        .and_then(|store| store.0.get(name))
        .map(Session::view)
        .or_else(|| {
            world
                .get_resource::<DetachedView>()
                .filter(|view| view.asset == name)
                .map(|view| view.view.clone())
        });
    let view = before_view.and_then(|before| {
        let mut after = before.clone();
        let (rig, selected) = match change {
            NodeEdit::Insert { rig, parent, index } => {
                let def = assets.0.rig(&rig)?;
                let mut path = parent.clone();
                let len = if parent.is_empty() {
                    def.root.len()
                } else {
                    camera_graph::node_at(def, &parent)?.children().len()
                };
                path.push(index.unwrap_or(len));
                if after.rig == rig {
                    after.insert_path(&path);
                }
                (rig, Some(path))
            }
            NodeEdit::Remove { rig, path } => {
                if after.rig == rig {
                    after.remove_path(&path);
                }
                (rig, None)
            }
            NodeEdit::Duplicate { rig, mut path } => {
                *path.last_mut()? += 1;
                if after.rig == rig {
                    after.insert_path(&path);
                }
                (rig, Some(path))
            }
            NodeEdit::Move { rig, path, to } => {
                let mut destination = path.clone();
                *destination.last_mut()? = to;
                if after.rig == rig {
                    after.move_paths(&path, &destination);
                }
                (rig, Some(destination))
            }
        };
        if after.rig != rig {
            after.rig = rig.clone();
            after.positions.clear();
            after.collapsed.clear();
        }
        let selected_after = selected.and_then(|path| assets.1.rig_index(&rig).map(|index| (index, path)));
        Some(HistoryView {
            before,
            after,
            selected_before: panel.selected_node.clone(),
            selected_after,
        })
    });
    if let Some(view) = &view {
        if let Some(mut store) = world.get_resource_mut::<Canvases>()
            && let Some(state) = store.0.get_mut(name)
        {
            state.restore_view(&view.after);
        } else {
            world
                .get_resource_or_insert_with(PendingViews::default)
                .0
                .insert(name.to_owned(), view.after.clone());
        }
    }
    commit_with_view(panel, world, name, label, None, assets, view)
}

fn commit_with_view(
    panel: &mut CameraPanel,
    world: &mut World,
    name: &str,
    label: &str,
    merge: Option<String>,
    assets: (CameraAsset, CameraAsset),
    view: Option<HistoryView>,
) -> Result<(), RpcError> {
    let _span = tracing::debug_span!("camera_canvas_edit").entered();
    let (before, after) = assets;
    let doc =
        super::sync_doc(panel, world, name).ok_or_else(|| reason_error("camera_unknown_asset", name))?;
    doc.clipboard_saved.get_or_insert_with(|| before.clone());
    doc.last.clone_from(&after);
    let document = doc.document();
    world
        .resource_mut::<CameraAssets>()
        .edit(name, |asset| asset.clone_from(&after));
    {
        let mut undo = world.get_resource_or_insert_with(UndoStack::new);
        if merge.is_none() {
            undo.seal();
        }
        undo.push(Box::new(AssetEdit {
            asset: name.to_owned(),
            before,
            after,
            label: label.to_owned(),
            merge: merge.clone(),
            document,
            view,
        }));
        if merge.is_none() {
            undo.seal();
        }
    }
    let active = world.resource::<CameraAssets>().revision(name);
    let working = world.resource::<CameraAssets>().working(name).cloned();
    if let Some(working) = working
        && let Some(mut store) = world.get_resource_mut::<Canvases>()
        && let Some(state) = store.0.get_mut(name)
    {
        state.sync(&working, active);
        state.edits += 1;
    }
    Ok(())
}

fn asset_edit(
    panel: &mut CameraPanel,
    state: &mut Session,
    world: &mut World,
    name: &str,
    params: &Value,
) -> Result<bool, RpcError> {
    if params.get("asset").is_some() {
        return Err(bad(tr!(
            "ed-camera-panel-canvas-error-nested-asset-is-forbidden",
            "Nested asset is forbidden."
        )));
    }
    let object = params.as_object().ok_or_else(|| {
        bad(tr!(
            "ed-camera-panel-canvas-error-edit-must-be-an-object",
            "edit must be an object."
        ))
    })?;
    for key in object.keys() {
        if !super::EDIT_PARAMS.iter().any(|field| field.name == key) {
            return Err(bad(tr!(
                "ed-camera-panel-canvas-unknown-edit-field",
                "Unknown edit field: { $field }",
                field = key.as_str()
            )));
        }
    }
    let op = super::op_of(params)?.to_owned();
    let before = state.last.clone();
    world.insert_resource(DetachedView {
        asset: name.to_owned(),
        view: state.view(),
    });
    let out = super::run_edit_op(panel, world, name, &op, params, None);
    world.remove_resource::<DetachedView>();
    out?;
    sync(state, world, name);
    let changed = before != state.last;
    state.edits += u64::from(changed);
    if changed
        && matches!(
            op.as_str(),
            "add_rig" | "remove_rig" | "duplicate_rig" | "move_rig" | "rename_rig"
        )
    {
        state.positions.clear();
        state.collapsed.clear();
    }
    Ok(changed)
}

fn edit_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let op = params["op"].as_str().ok_or_else(|| {
        bad(tr!(
            "ed-camera-panel-canvas-error-op-is-required",
            "op is required."
        ))
    })?;
    let fields: &[&str] = match op {
        "asset_edit" => &["edit"],
        "move_subtree" => &["rig", "path", "parent", "index"],
        "select" | "frame" => &["rig", "path"],
        "set_position" => &["rig", "path", "position"],
        "set_collapsed" => &["rig", "path", "collapsed"],
        "reset_layout" => &["rig"],
        _ => {
            return Err(bad(tr!(
                "ed-camera-panel-canvas-error-unknown-canvas-edit-op",
                "Unknown canvas edit op."
            )));
        }
    };
    strict(params, fields)?;
    with_session(world, params, true, |panel, state, world, name| {
        let changed = match op {
            "asset_edit" => asset_edit(panel, state, world, name, &params["edit"])?,
            "move_subtree" => {
                let rig = rig_name(params, state)?.to_owned();
                let path = node_path(params, state, &rig)?;
                let parent = path_param_parent(params)?;
                let slot = params["index"]
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or_else(|| {
                        bad(tr!(
                            "ed-camera-panel-canvas-error-index-must-be-a-nonnegative-integer",
                            "index must be a nonnegative integer."
                        ))
                    })?;
                let before = state.last.clone();
                let mut after = before.clone();
                let moved =
                    move_subtree(&mut after, &rig, &path, &parent, slot).map_err(super::edit_error)?;
                let changed = after != before;
                if changed {
                    let before_view = state.view();
                    let mut after_view = before_view.clone();
                    if rig == state.rig {
                        after_view.move_paths(&path, &moved);
                    } else {
                        after_view.rig.clone_from(&rig);
                        after_view.positions.clear();
                        after_view.collapsed.clear();
                    }
                    let next_selection = super::rig_index(world, name, &rig).map(|r| (r, moved.clone()));
                    let view = HistoryView {
                        before: before_view,
                        after: after_view.clone(),
                        selected_before: panel.selected_node.clone(),
                        selected_after: next_selection,
                    };
                    commit_with_view(
                        panel,
                        world,
                        name,
                        &tr!("ed-camera-panel-canvas-move", "Move camera subtree"),
                        None,
                        (before, after),
                        Some(view),
                    )?;
                    state.edits += 1;
                    sync(state, world, name);
                    state.restore_view(&after_view);
                }
                if changed {
                    panel.selected_node = super::rig_index(world, name, &rig).map(|r| (r, moved));
                }
                changed
            }
            _ => {
                let rig = rig_name(params, state)?.to_owned();
                validate_view(params, state, &rig, op)?;
                if rig != state.rig {
                    state.select_rig(&rig);
                    panel.selected_node = None;
                }
                match op {
                    "reset_layout" => {
                        state.positions.clear();
                        state.collapsed.clear();
                        state.invalidate();
                        // The automatic layout is shown whole again.
                        state.canvas_view = None;
                    }
                    "select" | "frame" => {
                        let selected = if params.get("path").is_some_and(|v| !v.is_null()) {
                            Some(node_path(params, state, &rig)?)
                        } else {
                            None
                        };
                        if op == "frame" {
                            if let Some(path) = &selected {
                                for depth in 1..path.len() {
                                    state.collapsed.remove(&path[..depth]);
                                }
                            }
                            state.invalidate();
                            state.project();
                            state.keys.frame = selected
                                .as_ref()
                                .and_then(|path| state.projection.as_ref()?.ids.get(path).copied());
                            state.keys.frame_epoch = state.keys.frame_epoch.saturating_add(1);
                            if state.keys.frame.is_none() {
                                // Framing the rig fits all its cards again.
                                state.canvas_view = None;
                            }
                        }
                        panel.selected_node =
                            selected.and_then(|path| super::rig_index(world, name, &rig).map(|r| (r, path)));
                    }
                    "set_position" => {
                        let path = node_path(params, state, &rig)?;
                        let pair = params["position"]
                            .as_array()
                            .filter(|p| p.len() == 2)
                            .ok_or_else(|| {
                                bad(tr!(
                                    "ed-camera-panel-canvas-error-position-pair",
                                    "position needs two finite coordinates."
                                ))
                            })?;
                        let coords: Option<Vec<f32>> = pair
                            .iter()
                            .map(|v| {
                                v.as_f64()
                                    .map(|n| n as f32)
                                    .filter(|n| n.is_finite() && n.abs() <= 1_000_000.0)
                            })
                            .collect();
                        let coords = coords.ok_or_else(|| {
                            bad(tr!(
                                "ed-camera-panel-canvas-error-position-bounds",
                                "position needs two bounded finite coordinates."
                            ))
                        })?;
                        state.positions.insert(path, egui::pos2(coords[0], coords[1]));
                        state.invalidate();
                    }
                    "set_collapsed" => {
                        let path = node_path(params, state, &rig)?;
                        let collapsed = params["collapsed"].as_bool().ok_or_else(|| {
                            bad(tr!(
                                "ed-camera-panel-canvas-error-collapsed-must-be-boolean",
                                "collapsed must be boolean."
                            ))
                        })?;
                        if collapsed {
                            state.collapsed.insert(path);
                        } else {
                            state.collapsed.remove(&path);
                        }
                        state.invalidate();
                    }
                    _ => {}
                }
                false
            }
        };
        Ok(
            json!({ "changed": changed, "session": state.token, "revision": state.revision, "selected_path": selected_path(panel, state) }),
        )
    })
}

fn validate_view(params: &Value, state: &Session, rig: &str, op: &str) -> Result<(), RpcError> {
    if op == "reset_layout" {
        return Ok(());
    }
    if matches!(op, "select" | "frame") && params.get("path").is_none_or(Value::is_null) {
        return Ok(());
    }
    let path = node_path(params, state, rig)?;
    if op == "set_position" {
        let values = params["position"]
            .as_array()
            .filter(|v| v.len() == 2)
            .ok_or_else(|| {
                bad(tr!(
                    "ed-camera-panel-canvas-error-position-needs-two-coordinates",
                    "position needs two coordinates."
                ))
            })?;
        if !values.iter().all(|value| {
            value
                .as_f64()
                .is_some_and(|n| n.is_finite() && n.abs() <= 1_000_000.0)
        }) {
            return Err(bad(tr!(
                "ed-camera-panel-canvas-error-position-finite",
                "position needs bounded finite coordinates."
            )));
        }
    }
    if op == "set_collapsed" {
        if params["collapsed"].as_bool().is_none() {
            return Err(bad(tr!(
                "ed-camera-panel-canvas-error-collapsed-must-be-boolean",
                "collapsed must be boolean."
            )));
        }
        if !state
            .last
            .rig(rig)
            .and_then(|rig| camera_graph::node_at(rig, &path))
            .is_some_and(|node| matches!(node, Node::Group { .. } | Node::When { .. }))
        {
            return Err(reason_error(
                "camera_panel_not_a_group",
                tr!(
                    "ed-camera-panel-canvas-error-only-a-container-can-collapse",
                    "Only a container can collapse."
                ),
            ));
        }
    }
    Ok(())
}

fn path_param_parent(params: &Value) -> Result<Path, RpcError> {
    path(params, "parent")
}

fn preview_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let op = params["op"].as_str().ok_or_else(|| {
        bad(tr!(
            "ed-camera-panel-canvas-error-op-is-required",
            "op is required."
        ))
    })?;
    strict(
        params,
        match op {
            "reset" => &["seed"],
            "step" => &["steps"],
            "mode" => &["value", "entity"],
            "set_param" | "set_var" => &["name", "value"],
            "set_input" => &["slot", "value"],
            "refresh_scene" | "run" | "pause" => &[],
            _ => {
                return Err(bad(tr!(
                    "ed-camera-panel-canvas-error-unknown-preview-op",
                    "Unknown preview op."
                )));
            }
        },
    )?;
    let step_count = if op == "step" {
        Some(
            params["steps"]
                .as_u64()
                .filter(|n| (1..=600).contains(n))
                .ok_or_else(|| {
                    bad(tr!(
                        "ed-camera-panel-canvas-error-steps-must-be-in-1-600",
                        "steps must be in 1..=600."
                    ))
                })? as usize,
        )
    } else {
        None
    };
    with_session(world, params, true, |panel, state, world, name| {
        match op {
            "pause" => state.preview.running = false,
            "mode" => {
                let live = match params["value"].as_str() {
                    Some("preview") => false,
                    Some("live_driver") => true,
                    _ => {
                        return Err(bad(tr!(
                            "ed-camera-panel-canvas-error-invalid-preview-mode",
                            "Invalid preview mode."
                        )));
                    }
                };
                let entity = if live {
                    Some(params["entity"].as_u64().ok_or_else(|| {
                        bad(tr!(
                            "ed-camera-panel-canvas-error-a-live-driver-entity-is-required",
                            "A live driver entity is required."
                        ))
                    })?)
                } else {
                    None
                };
                if live
                    && (panel.source != super::LiveSource::Play
                        || !super::play_running(world)
                        || !panel.play_framework
                        || !panel
                            .drivers
                            .iter()
                            .any(|driver| Some(driver.entity.to_bits()) == entity && driver.asset == name))
                {
                    return Err(reason_error(
                        "camera_canvas_preview_unavailable",
                        tr!(
                            "ed-camera-panel-canvas-error-live-driver",
                            "A matching play-world camera driver is required."
                        ),
                    ));
                }
                state.preview.live = live;
                if let Some(entity) = entity.and_then(Entity::try_from_bits) {
                    panel.selected_driver = Some(entity);
                }
                state.preview.entity = entity;
                state.preview.running = false;
            }
            "reset" | "refresh_scene" => {
                if state.preview.live {
                    return Err(reason_error(
                        "camera_canvas_preview_unavailable",
                        tr!(
                            "ed-camera-panel-canvas-error-switch-to-preview-to-reset",
                            "Switch to Preview to reset."
                        ),
                    ));
                }
                let seed = match params.get("seed") {
                    Some(value) => value.as_u64().ok_or_else(|| {
                        bad(tr!(
                            "ed-camera-panel-canvas-error-seed-must-be-an-unsigned-integer",
                            "seed must be an unsigned integer."
                        ))
                    })?,
                    None => state.preview.seed,
                };
                if op == "refresh_scene" {
                    state.preview.refresh(world, &state.last, state.revision)?;
                } else {
                    state.preview.reset(world, &state.last, state.revision, seed)?;
                }
            }
            "run" | "step" => {
                super::canvas_preview::Preview::validate(&state.last)?;
                if panel.tab != CameraTab::Graph || !state.ready || state.preview.live {
                    return Err(reason_error(
                        "camera_canvas_preview_unavailable",
                        tr!(
                            "ed-camera-panel-canvas-error-visible-preview",
                            "A visible Preview canvas is required."
                        ),
                    ));
                }
                if state.preview.stale {
                    state.preview.bind(&state.last, state.revision)?;
                }
                if op == "run" {
                    state.preview.core_mut()?;
                    state.preview.running = true;
                } else {
                    let count = step_count.unwrap_or(1);
                    state.preview.running = false;
                    state.preview.step(count)?;
                }
            }
            "set_param" => {
                let key = bounded_name(params, "name")?;
                let like = state
                    .last
                    .params
                    .get(key)
                    .ok_or_else(|| reason_error("camera_unknown_name", key))?;
                let value = super::param_from_json(like, &params["value"]).ok_or_else(|| {
                    reason_error(
                        "camera_bad_value",
                        tr!(
                            "ed-camera-panel-canvas-error-invalid-parameter-value",
                            "Invalid parameter value."
                        ),
                    )
                })?;
                state.preview.set_param(key, value)?;
            }
            "set_var" => {
                let key = bounded_name(params, "name")?;
                let like = state
                    .last
                    .variables
                    .iter()
                    .find(|v| v.name == key)
                    .ok_or_else(|| reason_error("camera_unknown_name", key))?
                    .default;
                let value = match like {
                    VarValue::Bool(_) => params["value"].as_bool().map(VarValue::Bool),
                    VarValue::Float(_) => params["value"].as_f64().map(|n| VarValue::Float(n as f32)),
                    VarValue::Vec3(_) => params["value"].as_array().filter(|v| v.len() == 3).and_then(|v| {
                        Some(VarValue::Vec3([
                            v[0].as_f64()? as f32,
                            v[1].as_f64()? as f32,
                            v[2].as_f64()? as f32,
                        ]))
                    }),
                    VarValue::YawPitch(..) => params["value"]["yaw"].as_f64().and_then(|yaw| {
                        Some(VarValue::YawPitch(
                            yaw as f32,
                            params["value"]["pitch"].as_f64()? as f32,
                        ))
                    }),
                }
                .ok_or_else(|| {
                    reason_error(
                        "camera_bad_value",
                        tr!(
                            "ed-camera-panel-canvas-error-invalid-variable-value",
                            "Invalid variable value."
                        ),
                    )
                })?;
                state.preview.set_var(key, value)?;
            }
            "set_input" => {
                let slot = bounded_name(params, "slot")?;
                let values = params["value"]
                    .as_array()
                    .filter(|v| v.len() == 2)
                    .ok_or_else(|| {
                        bad(tr!(
                            "ed-camera-panel-canvas-error-input-requires-two-numbers",
                            "Input requires two numbers."
                        ))
                    })?;
                let a = values[0].as_f64().ok_or_else(|| {
                    bad(tr!(
                        "ed-camera-panel-canvas-error-input-requires-two-numbers",
                        "Input requires two numbers."
                    ))
                })? as f32;
                let b = values[1].as_f64().ok_or_else(|| {
                    bad(tr!(
                        "ed-camera-panel-canvas-error-input-requires-two-numbers",
                        "Input requires two numbers."
                    ))
                })? as f32;
                state.preview.set_input(slot, [a, b])?;
            }
            _ => {}
        }
        Ok(state
            .preview
            .json(state.revision, matching_live(panel, state, name)))
    })
}

const fn required(name: &'static str, kind: &'static str, description: &'static str) -> ParamSchema {
    ParamSchema {
        name,
        kind,
        required: true,
        description,
    }
}

pub(crate) fn methods() -> Vec<(MethodSchema, Handler)> {
    const GET: &[ParamSchema] = &[super::param(
        "asset",
        "string",
        "Camera asset; defaults to the selected asset.",
    )];
    const EDIT: &[ParamSchema] = &[
        super::param("asset", "string", "Camera asset; defaults to the selected asset."),
        required(
            "session",
            "string",
            "Opaque canvas session from camera_canvas_get.",
        ),
        required("revision", "integer", "Current semantic revision."),
        required("op", "string", "Canvas edit or preview operation."),
        super::param("rig", "string", "Rig name."),
        super::param("path", "array", "Node path."),
        super::param("parent", "array", "Destination parent path."),
        super::param("index", "integer", "Pre-edit insertion slot."),
        super::param("position", "array", "Two graph-space coordinates."),
        super::param("collapsed", "boolean", "Collapsed flag."),
        super::param(
            "edit",
            "object",
            "Existing camera_panel_edit operation without asset.",
        ),
    ];
    const PREVIEW: &[ParamSchema] = &[
        super::param("asset", "string", "Camera asset; defaults to the selected asset."),
        required(
            "session",
            "string",
            "Opaque canvas session from camera_canvas_get.",
        ),
        required("revision", "integer", "Current semantic revision."),
        required("op", "string", "Canvas edit or preview operation."),
        super::param("seed", "integer", "Preview seed."),
        super::param("steps", "integer", "Fixed steps, 1 through 600."),
        super::param("value", "any", "Mode or typed override value."),
        super::param("entity", "integer", "Live driver entity."),
        super::param("name", "string", "Parameter or variable name."),
        super::param("slot", "string", "Input slot name."),
    ];
    vec![
        (
            MethodSchema {
                name: "editor.camera_canvas_get",
                tool: "camera_canvas_get",
                description: "Read the camera node canvas and isolated preview.",
                params: GET,
                result: "{ asset, session, revision, rig, selected_path, nodes, links, view, preview, counters }",
                mutating: false,
                permission: Permission::Read,
            },
            get as Handler,
        ),
        (
            MethodSchema {
                name: "editor.camera_canvas_edit",
                tool: "camera_canvas_edit",
                description: "Edit the camera tree on global undo, or change session-only canvas view state.",
                params: EDIT,
                result: "{ changed, session, revision, selected_path }",
                mutating: true,
                permission: Permission::EditScene,
            },
            edit_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.camera_canvas_preview",
                tool: "camera_canvas_preview",
                description: "Control the isolated fixed-step camera preview without editing the scene or asset.",
                params: PREVIEW,
                result: "{ mode, running, tick, seed, source_revision, evaluated_revision, stale, status, pose, trace, diagnostics, evaluation_steps, overrides, live }",
                mutating: true,
                permission: Permission::EditScene,
            },
            preview_method as Handler,
        ),
    ]
}

fn publish_bounds(ctx: &egui::Context, id: egui::Id, rect: egui::Rect) {
    if rect.is_finite() {
        ctx.accesskit_node_builder(id, |node| {
            node.set_bounds(egui::accesskit::Rect {
                x0: f64::from(rect.min.x),
                y0: f64::from(rect.min.y),
                x1: f64::from(rect.max.x),
                y1: f64::from(rect.max.y),
            })
        });
    }
}

fn card_control(ui: &egui::Ui, response: egui::Response) -> egui::Response {
    let transform = ui
        .ctx()
        .layer_transform_to_global(ui.layer_id())
        .unwrap_or_default();
    publish_bounds(ui.ctx(), response.id, transform * response.rect);
    response
}

struct Viewer<'a> {
    selected: &'a mut Option<Path>,
    rects: &'a mut BTreeMap<Path, egui::Rect>,
    extents: &'a mut BTreeMap<Path, egui::Rect>,
    transform: egui::emath::TSTransform,
    /// The transform this widget id drew last frame (see `CanvasView::settle`).
    expected: Option<egui::emath::TSTransform>,
    /// The transform to impose this frame, unless the user moves the view.
    place: Option<egui::emath::TSTransform>,
    /// The user panned or zoomed this frame.
    moved: bool,
    pending: &'a mut Option<Value>,
    refusal: &'a mut Option<RpcError>,
    rig: &'a str,
    tokens: std::sync::Arc<crate::theme::ThemeTokens>,
    palette: &'a mut bool,
    states: Option<&'a BTreeMap<usize, bool>>,
}

impl SnarlViewer<Card> for Viewer<'_> {
    fn title(&mut self, node: &Card) -> String {
        tr!(
            "ed-camera-panel-canvas-card-title",
            "{ $kind } · { $index }",
            kind = node.kind.as_str(),
            index = node.index
        )
    }
    fn show_header(
        &mut self,
        id: NodeId,
        _: &[InPin],
        _: &[OutPin],
        ui: &mut egui::Ui,
        snarl: &mut Snarl<Card>,
    ) {
        let card = &snarl[id];
        let title = self.title(card);
        let response = ui.selectable_label(self.selected.as_ref() == Some(&card.path), title);
        if card_control(ui, response).clicked() {
            *self.selected = Some(card.path.clone());
        }
    }
    fn inputs(&mut self, node: &Card) -> usize {
        if node.container { 3 } else { 2 }
    }
    fn outputs(&mut self, node: &Card) -> usize {
        if node.container { 2 } else { 1 }
    }
    fn show_input(
        &mut self,
        pin: &InPin,
        ui: &mut egui::Ui,
        snarl: &mut Snarl<Card>,
    ) -> impl egui_snarl::ui::SnarlPin + 'static {
        ui.label(if pin.id.input == 0 {
            tr!("ed-camera-panel-canvas-before", "Insert before")
        } else if snarl[pin.id.node].container && pin.id.input == 1 {
            tr!("ed-camera-panel-canvas-inside", "Insert inside")
        } else {
            tr!("ed-camera-panel-canvas-after", "Insert after")
        });
        PinInfo::circle().with_fill(self.tokens.signal)
    }
    fn show_output(
        &mut self,
        pin: &OutPin,
        ui: &mut egui::Ui,
        _: &mut Snarl<Card>,
    ) -> impl egui_snarl::ui::SnarlPin + 'static {
        ui.label(if pin.id.output == 0 {
            tr!("ed-camera-panel-canvas-subtree", "Move subtree")
        } else {
            tr!("ed-camera-panel-canvas-children", "Children")
        });
        PinInfo::circle().with_fill(self.tokens.signal)
    }
    fn has_body(&mut self, _: &Card) -> bool {
        true
    }
    fn show_body(
        &mut self,
        node: NodeId,
        _: &[InPin],
        _: &[OutPin],
        ui: &mut egui::Ui,
        snarl: &mut Snarl<Card>,
    ) {
        let card = &snarl[node];
        ui.set_max_width(crate::graph_kit::preview::NODE_SWATCH_SIDE * 4.0);
        let response = ui.selectable_label(
            self.selected.as_ref() == Some(&card.path),
            tr!(
                "ed-camera-panel-canvas-settings",
                "Settings · { $path }",
                path = format!("{:?}", card.path)
            ),
        );
        if card_control(ui, response).clicked() {
            *self.selected = Some(card.path.clone());
        }
        ui.add(egui::Label::new(egui::RichText::new(&card.summary).weak()).wrap());
        if let Some(skipped) = self.states.and_then(|states| states.get(&card.index)) {
            ui.colored_label(
                if *skipped {
                    self.tokens.warn
                } else {
                    self.tokens.accents.active
                },
                if *skipped {
                    tr!("ed-camera-panel-canvas-skipped", "Skipped")
                } else {
                    tr!("ed-camera-panel-canvas-evaluated", "Evaluated")
                },
            );
        }
        for issue in &card.issues {
            crate::graph_kit::badges::count_badge(
                ui,
                if issue.is_error() {
                    crate::graph_kit::badges::Severity::Error
                } else {
                    crate::graph_kit::badges::Severity::Warning
                },
                1,
                &issue.message,
            );
        }

        if card.disabled {
            crate::graph_kit::badges::count_badge(
                ui,
                crate::graph_kit::badges::Severity::Warning,
                1,
                &tr!("ed-camera-panel-canvas-disabled", "This group is disabled."),
            );
        }
    }
    fn node_frame(
        &mut self,
        frame: egui::Frame,
        id: NodeId,
        _: &[InPin],
        _: &[OutPin],
        snarl: &Snarl<Card>,
    ) -> egui::Frame {
        let frame = frame.fill(self.tokens.raised);
        if self.selected.as_ref() == Some(&snarl[id].path) {
            frame.stroke(egui::Stroke::new(
                crate::theme::FOCUS_RING_WIDTH,
                self.tokens.accents.select,
            ))
        } else {
            frame
        }
    }
    fn current_transform(&mut self, transform: &mut egui::emath::TSTransform, _: &mut Snarl<Card>) {
        // egui-snarl applies this after its own pan/zoom handling and stores the result as the
        // widget's view, so the panel's fit or held view takes effect in the same frame.
        let (settled, moved) = CanvasView::settle(*transform, self.expected, self.place);
        *transform = settled;
        self.moved |= moved;
        self.transform = settled;
    }
    fn final_node_rect(&mut self, id: NodeId, rect: egui::Rect, ui: &mut egui::Ui, snarl: &mut Snarl<Card>) {
        // `rect` is in graph units and includes the frame margin egui-snarl draws outside the
        // card's position; the fit bounds cards by it, drawn on screen or not.
        if let Some(info) = snarl.get_node_info(id) {
            let extent = rect.translate(-info.pos.to_vec2());
            let path = &info.value.path;
            match self.extents.get_mut(path) {
                Some(known) => *known = extent,
                None => {
                    self.extents.insert(path.clone(), extent);
                }
            }
        }
        if ui.is_rect_visible(rect) {
            let to_global = ui
                .ctx()
                .layer_transform_to_global(ui.layer_id())
                .unwrap_or(self.transform);
            self.rects.insert(snarl[id].path.clone(), to_global * rect);
        }
    }
    fn connect(&mut self, from: &OutPin, to: &InPin, snarl: &mut Snarl<Card>) {
        if from.id.output != 0 {
            *self.refusal = Some(bad(tr!(
                "ed-camera-panel-canvas-incompatible-socket",
                "Use the subtree handle to connect to an insertion socket."
            )));
            return;
        }
        let source = &snarl[from.id.node];
        let target = &snarl[to.id.node];
        let (parent, index) = if target.container && to.id.input == 1 {
            (target.path.clone(), 0)
        } else {
            (
                target.path[..target.path.len().saturating_sub(1)].to_vec(),
                target.path.last().copied().unwrap_or(0) + usize::from(to.id.input > 0),
            )
        };
        *self.pending = Some(
            json!({ "op": "move_subtree", "rig": self.rig, "path": source.path, "parent": parent, "index": index }),
        );
    }
    fn disconnect(&mut self, _: &OutPin, _: &InPin, _: &mut Snarl<Card>) {}
    fn drop_inputs(&mut self, _: &InPin, _: &mut Snarl<Card>) {}
    fn drop_outputs(&mut self, _: &OutPin, _: &mut Snarl<Card>) {}
    fn has_graph_menu(&mut self, _: egui::Pos2, _: &mut Snarl<Card>) -> bool {
        true
    }
    fn show_graph_menu(&mut self, _: egui::Pos2, ui: &mut egui::Ui, _: &mut Snarl<Card>) {
        if ui
            .button(tr!("ed-camera-panel-canvas-add", "Add camera node…"))
            .clicked()
        {
            *self.palette = true;
            ui.close();
        }
    }
}

fn command_params(name: &str, state: &Session, mut params: Value) -> Value {
    params["asset"] = json!(name);
    params["session"] = json!(state.token);
    params["revision"] = json!(state.revision);
    params
}

/// The driver the live preview of asset `name` shows: the selected one when it runs that asset,
/// else the first that does.
fn live_driver_for(panel: &CameraPanel, name: &str) -> Option<Entity> {
    let mut shown = panel.drivers.iter().filter(|driver| driver.asset == name);
    shown
        .clone()
        .find(|driver| Some(driver.entity) == panel.selected_driver)
        .or_else(|| shown.next())
        .map(|driver| driver.entity)
}

pub(super) fn draw(ui: &mut egui::Ui, panel: &mut CameraPanel, world: &mut World) {
    let _span = tracing::debug_span!("camera_canvas").entered();
    let Some(name) = panel.selected_asset.clone() else {
        ui.weak(tr!(
            "ed-camera-panel-no-camera-asset-is-loaded-2",
            "No camera asset is loaded."
        ));
        return;
    };
    let mut save_record = None;
    super::save_shortcut(ui, panel, world, &name, &mut save_record);
    if save_record.is_some() {
        panel.last_call = save_record;
    }
    let Some(assets) = world.get_resource::<CameraAssets>() else {
        return;
    };
    let Some(asset) = assets.working(&name).cloned() else {
        return;
    };
    let revision = assets.revision(&name);
    let external = panel.docs.get(&name).is_some_and(|doc| doc.last != asset);
    super::sync_doc(panel, world, &name);
    let mut store = world.remove_resource::<Canvases>().unwrap_or_default();
    let state = store
        .0
        .entry(name.clone())
        .or_insert_with(|| Session::new(asset.clone(), revision));
    state.sync(&asset, revision);
    if panel.source != super::LiveSource::Play || !super::play_running(world) {
        state.preview.entity = None;
    }
    let window = window_serial(world);
    if state.window != window {
        // Another OS window gives the canvas another viewport (and egui context), so fit afresh.
        state.canvas_view = None;
    }
    state.window = window;
    if external {
        state.positions.clear();
        state.collapsed.clear();
        state.rig_views.clear();
        state.invalidate();
    }
    let form_rig = panel.selected_node.as_ref().and_then(|(index, path)| {
        state
            .last
            .rigs
            .get(*index)
            .filter(|rig| camera_graph::node_at(rig, path).is_some())
            .map(|rig| rig.name.clone())
    });
    if let Some(rig) = form_rig {
        state.select_rig(&rig);
    }
    state.visible_since_pump = true;
    state.was_visible = true;
    let mut pending = None;
    let mut preview_op = None;
    let mut legacy_op = None;
    let mut step = None;
    let mut picked = panel
        .selected_node
        .as_ref()
        .filter(|(r, _)| state.last.rigs.get(*r).is_some_and(|rig| rig.name == state.rig))
        .map(|(_, path)| path.clone());
    let mut selected_rig = state.rig.clone();
    ui.horizontal_wrapped(|ui| {
        let label = ui.label(tr!("ed-camera-panel-canvas-rig", "Rig"));
        egui::ComboBox::from_id_salt("camera-canvas-rig")
            .selected_text(&state.rig)
            .show_ui(ui, |ui| {
                for rig in &state.last.rigs {
                    ui.selectable_value(&mut selected_rig, rig.name.clone(), &rig.name);
                }
            })
            .response
            .labelled_by(label.id);
        if ui
            .button(tr!("ed-camera-panel-canvas-add", "Add camera node…"))
            .clicked()
        {
            state.palette = true;
        }
        if ui
            .button(tr!("ed-camera-panel-canvas-frame-all", "Frame all"))
            .clicked()
        {
            state.keys.frame = None;
            state.keys.frame_epoch = state.keys.frame_epoch.saturating_add(1);
            state.canvas_view = None;
        }
        if ui
            .button(tr!("ed-camera-panel-canvas-reset-layout", "Reset layout"))
            .clicked()
        {
            pending = Some(json!({"op":"reset_layout", "rig": state.rig}));
        }
        if ui.button(tr!("ed-camera-panel-canvas-undo", "Undo")).clicked() {
            step = Some(false);
        }
        if ui.button(tr!("ed-camera-panel-canvas-redo", "Redo")).clicked() {
            step = Some(true);
        }
        if ui.button(tr!("ed-camera-panel-canvas-save", "Save")).clicked() {
            let result = super::save_from_panel(panel, world, &name);
            panel.last_call = Some(super::CallRecord::of(
                "camera.save",
                super::LiveSource::Edit,
                result,
            ));
        }
    });
    let clipboard_toolbar = clip::fixed_toolbar(
        ui,
        panel.selected_node.is_some(),
        !asset.rigs.is_empty(),
        panel.clipboard_at,
    );
    if selected_rig != state.rig {
        state.select_rig(&selected_rig);
        picked = None;
    }
    if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        state.palette = false;
        state.query.clear();
    }
    state.project();
    let projection = state.projection.as_ref();
    let paths: Vec<Path> = projection
        .into_iter()
        .flat_map(|p| p.ids.keys().cloned())
        .collect();
    crate::graph_kit::canvas::follow_anchor(&mut state.keys, picked.as_ref(), &paths);
    let names: Vec<String> = paths
        .iter()
        .map(|path| {
            let card = &state.projection.as_ref().map(|p| &p.snarl[p.ids[path]]);
            card.map_or_else(String::new, |card| {
                tr!(
                    "ed-camera-panel-canvas-list-row",
                    "{ $kind } at { $path }",
                    kind = card.kind.as_str(),
                    path = format!("{path:?}")
                )
            })
        })
        .collect();
    let heading = tr!("ed-camera-panel-canvas-nodes", "Camera nodes");
    let noun = tr!("ed-camera-panel-canvas-node", "node");
    let rows = crate::canvas_keys::GraphRows {
        len: paths.len(),
        name: &|row| names.get(row).cloned().unwrap_or_default(),
        selected: picked
            .as_ref()
            .and_then(|p| paths.iter().position(|path| path == p)),
        kinds: &|_, query| {
            crate::graph_kit::search::rank(
                edit::NODE_KINDS.iter(),
                query,
                |_| true,
                |kind| vec![(*kind).to_string()],
            )
            .into_iter()
            .map(|k| (*k).to_owned())
            .collect()
        },
        named_outputs: false,
        read_only: false,
        input_pins: false,
        deletable: true,
        heading: &heading,
        noun: &noun,
    };
    for action in crate::canvas_keys::graph_keys_ui(ui, "camera-canvas-list", &mut state.keys, &rows) {
        use crate::canvas_keys::GraphAction;
        match action {
            GraphAction::Activate(row) => {
                if let Some(path) = paths.get(row) {
                    picked = Some(path.clone());
                    state.keys.frame = state.projection.as_ref().and_then(|p| p.ids.get(path).copied());
                }
            }
            GraphAction::Delete(row) => {
                if let Some(path) = paths.get(row) {
                    legacy_op = Some(json!({ "op":"remove_node", "rig":state.rig, "node":path }));
                }
            }
            GraphAction::AddAfter(row, kind) => {
                if let Some(path) = paths.get(row) {
                    legacy_op = Some(
                        json!({ "op":"add_node", "rig":state.rig, "parent":&path[..path.len()-1], "index":path.last().copied().unwrap_or(0) + 1, "kind":kind }),
                    );
                }
            }
            GraphAction::Nudge(row, delta) => {
                if let Some(path) = paths.get(row) {
                    let position = state
                        .projection
                        .as_ref()
                        .and_then(|p| p.snarl.get_node_info(p.ids[path]))
                        .map_or(egui::Pos2::ZERO, |node| node.pos);
                    state
                        .positions
                        .insert(path.clone(), position + egui::vec2(delta[0], delta[1]));
                    state.invalidate();
                }
            }
            GraphAction::Connect(row, form) => {
                if let (Some(path), Some(index)) =
                    (paths.get(row), names.iter().position(|name| name == &form.target))
                {
                    let target = &paths[index];
                    pending = Some(
                        json!({ "op":"move_subtree", "rig":state.rig, "path":path, "parent":&target[..target.len()-1], "index":target.last().copied().unwrap_or(0) }),
                    );
                }
            }
        }
    }
    ui.horizontal_wrapped(|ui| {
        let label = ui.label(tr!("ed-camera-panel-canvas-parent", "Parent path (empty for root)"));
        ui.add(crate::controls::floor_text_line(ui, &mut state.parent_text)).labelled_by(label.id);
        let label = ui.label(tr!("ed-camera-panel-canvas-slot", "Insertion slot"));
        ui.add(egui::DragValue::new(&mut state.slot).range(0..=1_000_000)).labelled_by(label.id);
        if ui.add_enabled(picked.is_some(), egui::Button::new(tr!("ed-camera-panel-canvas-move-to-slot", "Move to slot"))).clicked() {
            let parsed: Result<Vec<usize>, _> = state.parent_text.split(',').filter(|s| !s.trim().is_empty()).map(|part| part.trim().parse()).collect();
            match parsed {
                Ok(parent) => pending = Some(json!({ "op":"move_subtree", "rig":state.rig, "path":picked, "parent":parent, "index":state.slot })),
                Err(_) => panel.last_call = Some(super::CallRecord::of("camera.move", super::LiveSource::Edit, Err(bad(tr!("ed-camera-panel-canvas-error-parent-path", "Parent path must contain comma-separated indices."))))),
            }
        }
        if ui.add_enabled(picked.is_some(), egui::Button::new(tr!("ed-camera-panel-canvas-collapse", "Collapse / expand"))).clicked() && let Some(path) = &picked {
            pending = Some(json!({ "op":"set_collapsed", "rig":state.rig, "path":path, "collapsed":!state.collapsed.contains(path) }));
        }
    });
    if state.palette {
        let hint = tr!("ed-camera-panel-canvas-search", "Search camera node kinds");
        let search = crate::graph_kit::search::SearchList {
            hint: &hint,
            spoken: &hint,
            max_hits: edit::NODE_KINDS.len(),
            max_height: ui.spacing().interact_size.y * 6.0,
            empty: None,
            width: None,
        };
        if let Some(kind) = search.show(
            ui,
            &mut state.query,
            |query| {
                crate::graph_kit::search::rank(
                    edit::NODE_KINDS.iter(),
                    query,
                    |_| true,
                    |kind| vec![(*kind).to_string()],
                )
            },
            |kind| (*kind).to_string(),
        ) {
            let parent: Result<Vec<usize>, _> = state
                .parent_text
                .split(',')
                .filter(|p| !p.trim().is_empty())
                .map(|p| p.trim().parse())
                .collect();
            if let Ok(parent) = parent {
                legacy_op = Some(
                    json!({ "op":"add_node", "rig":state.rig, "parent":parent, "index":state.slot, "kind":kind }),
                );
            }
            state.palette = false;
        }
    }
    state.project();
    if ui.input(|input| input.pointer.primary_pressed()) {
        state.drag_positions = Some(state.positions.clone());
    }
    let mut projection = state
        .projection
        .take()
        .unwrap_or_else(|| super::canvas_model::Projection {
            snarl: Snarl::new(),
            ids: BTreeMap::new(),
            links: Vec::new(),
            overview: Default::default(),
        });
    if state.pixels_per_point != ui.ctx().pixels_per_point() {
        // A scale change alters the available logical viewport, so fit its cards again.
        state.widget_epoch = state.widget_epoch.saturating_add(1);
        state.canvas_view = None;
    }
    let size = egui::vec2(
        ui.available_width(),
        (ui.available_height().min(ui.ctx().content_rect().height()) * 0.45)
            .max(ui.spacing().interact_size.y * 6.0),
    );
    let scope = egui::Id::new(("camera-graph-kit", &state.token, &state.rig));
    let canvas_id = scope.with((state.keys.frame_epoch, state.widget_epoch));
    let framed = state.keys.frame.take();
    let held = CanvasView::held(state.canvas_view.as_ref(), scope);
    // egui-snarl's content rect is the allocated canvas less its frame's symmetric margin, so the
    // allocation's center and (within the fit margin) its size place the cards.
    let fit = if held || framed.is_some() {
        None
    } else {
        super::canvas_model::fit_view(
            super::canvas_model::card_bounds(&projection, &state.extents),
            egui::Rect::from_min_size(ui.next_widget_position(), size),
        )
    };
    // The transform this widget id drew last frame, kept in egui memory like egui-snarl's own
    // view so both are lost together (a new id, or a context that never drew this canvas). One
    // entry per scope, tagged with the widget id, so retired ids leave nothing behind.
    let memory = scope.with("camera-canvas-view");
    let expected = ui
        .ctx()
        .data(|data| data.get_temp::<(egui::Id, egui::emath::TSTransform)>(memory))
        .and_then(|(id, drawn)| (id == canvas_id).then_some(drawn));
    let place = CanvasView::place(state.canvas_view.as_ref(), scope, framed.is_some(), expected, fit);
    state.rects.clear();
    let mut refusal = None;
    let mut viewer = Viewer {
        selected: &mut picked,
        rects: &mut state.rects,
        extents: &mut state.extents,
        transform: Default::default(),
        expected,
        place,
        moved: false,
        pending: &mut pending,
        refusal: &mut refusal,
        rig: &state.rig,
        tokens: crate::theme::ui_tokens(ui.ctx()),
        palette: &mut state.palette,
        states: if state.preview.stale || state.preview.live {
            None
        } else {
            state.preview.trace_states.get(&state.rig)
        },
    };
    let style = SnarlStyle {
        collapsible: Some(false),
        ..SnarlStyle::new()
    };
    let widget = SnarlWidget::new()
        .id_salt(canvas_id)
        .style(style)
        .min_size(size)
        .max_size(size);
    let canvas_rect = egui::Rect::from_min_size(ui.next_widget_position(), size).intersect(ui.clip_rect());
    let label = tr!("ed-camera-panel-canvas-accessible", "Camera rig node canvas");
    let rig_index = super::rig_index(world, &name, &state.rig).unwrap_or(0);
    let (response, boxed) = ui
        .allocate_ui(size, |ui| {
            ui.set_clip_rect(ui.clip_rect().intersect(canvas_rect));
            let mut response = crate::graph_kit::canvas::show(
                ui,
                &widget,
                &mut projection.snarl,
                &mut viewer,
                framed,
                &label,
            );
            response.rect = canvas_rect;
            response.interact_rect = canvas_rect;
            publish_bounds(ui.ctx(), response.id, canvas_rect);
            let boxed = if framed.is_none() {
                clip::snarl_box(
                    ui,
                    &widget,
                    &projection.snarl,
                    |card| Some((rig_index, card.path.clone())),
                    &mut panel.clipboard_box,
                )
            } else {
                None
            };
            (response, boxed)
        })
        .inner;
    let transform = viewer.transform;
    let moved = viewer.moved;
    drop(viewer);
    ui.ctx()
        .data_mut(|data| data.insert_temp(memory, (canvas_id, transform)));
    state.canvas_view = Some(CanvasView {
        scope,
        transform,
        held: held || moved || framed.is_some(),
    });
    if let Some(error) = refusal {
        panel.last_call = Some(super::CallRecord::of(
            "camera.canvas",
            super::LiveSource::Edit,
            Err(error),
        ));
    }
    if let Some(at) = clip::cursor(&response, transform) {
        panel.clipboard_at = at;
    }
    let clipboard_action = clipboard_toolbar.or_else(|| clip::shortcut(&response, panel.clipboard_at));
    state.rect = Some(response.rect);
    state.pixels_per_point = ui.ctx().pixels_per_point();
    state.ready = true;
    if response.hovered()
        && !ui.ctx().egui_wants_keyboard_input()
        && ui.input(|i| i.key_pressed(egui::Key::Space) || i.key_pressed(egui::Key::Tab))
    {
        state.palette = true;
    }
    let mut moved = false;
    for (path, id) in &projection.ids {
        if let Some(info) = projection.snarl.get_node_info(*id) {
            moved |= state.positions.get(path) != Some(&info.pos);
            state.positions.insert(path.clone(), info.pos);
        }
    }
    if moved {
        state.generation = state.generation.saturating_add(1);
        // A card dragged by hand holds the view, so dropping it never refits the canvas.
        if let Some(view) = &mut state.canvas_view {
            view.held = true;
        }
    }
    state.projection = Some(projection);
    if ui.input(|input| input.key_pressed(egui::Key::Escape))
        && let Some(positions) = state.drag_positions.take()
    {
        state.positions = positions;
        state.invalidate();
        state.keys.frame_epoch = state.keys.frame_epoch.saturating_add(1);
    }
    if ui.input(|input| input.pointer.primary_released()) {
        state.drag_positions = None;
    }
    let previous_selection = panel.selected_node.clone();
    panel.selected_node =
        picked.and_then(|path| super::rig_index(world, &name, &state.rig).map(|rig| (rig, path)));
    if panel.selected_node != previous_selection {
        panel.clipboard_selection.clear();
    }
    if let Some(nodes) = boxed {
        super::clipboard::select(panel, nodes);
    }
    if !ui.input(|i| i.pointer.any_down())
        && !ui.ctx().text_edit_focused()
        && let Some(mut undo) = world.get_resource_mut::<UndoStack>()
    {
        undo.seal();
    }
    if !state.preview.live
        && state.preview.stale
        && super::canvas_preview::Preview::validate(&state.last).is_ok()
    {
        let _ = state.preview.bind(&state.last, state.revision);
    }
    if state.preview.stale
        && let Err(error) = super::canvas_preview::Preview::validate(&state.last)
    {
        state.preview.diagnostics = vec![error.message];
    }
    let frame = ui.ctx().cumulative_frame_nr();
    if state.preview.running && state.drawn_frame != Some(frame) {
        let _ = state.preview.step(1);
        ui.ctx().request_repaint();
    }
    state.drawn_frame = Some(frame);
    ui.horizontal_wrapped(|ui| {
        ui.strong(tr!("ed-camera-panel-canvas-preview", "Preview"));
        let mut mode = state.preview.live;
        let label = ui.label(tr!("ed-camera-panel-canvas-preview-mode", "Preview mode"));
        egui::ComboBox::from_id_salt("camera-canvas-preview-mode")
            .selected_text(if mode { tr!("ed-camera-panel-canvas-live-driver", "Live driver") } else { tr!("ed-camera-panel-canvas-preview", "Preview") })
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut mode, false, tr!("ed-camera-panel-canvas-preview", "Preview"));
                ui.selectable_value(&mut mode, true, tr!("ed-camera-panel-canvas-live-driver", "Live driver"));
            }).response.labelled_by(label.id);
        if mode != state.preview.live {
            let entity = live_driver_for(panel, &name);
            preview_op = Some(json!({ "op":"mode", "value":if mode { "live_driver" } else { "preview" }, "entity":entity.map(Entity::to_bits) }));
        }
        for (op, label) in [
            ("run", tr!("ed-camera-panel-canvas-run", "Run")),
            ("pause", tr!("ed-camera-panel-canvas-pause", "Pause")),
            ("step", tr!("ed-camera-panel-canvas-step", "Step")),
            ("reset", tr!("ed-camera-panel-canvas-reset", "Reset")),
            ("refresh_scene", tr!("ed-camera-panel-canvas-refresh", "Refresh scene")),
        ] {
            if ui.button(label).clicked() {
                preview_op = Some(json!({ "op":op }));
            }
        }
    });
    if let Some(command) = state.preview.overrides_ui(ui, &state.last) {
        preview_op = Some(command);
    }
    if let Some(params) = &mut preview_op
        && params["op"] == "step"
    {
        params["steps"] = json!(1);
    }
    let device = world.get_resource::<regia_render::RenderDevice>().cloned();
    if state.preview.live {
        match matching_live(panel, state, &name) {
            Some(live) => {
                ui.monospace(tr!(
                    "ed-camera-panel-canvas-live-pose",
                    "Live camera: { $pose }",
                    pose = live["pose"].to_string()
                ));
            }
            None => {
                ui.weak(tr!(
                    "ed-camera-panel-canvas-live-missing",
                    "The selected live driver has no matching snapshot."
                ));
            }
        }
    } else {
        state.preview.draw(ui, device.as_ref(), state.revision);
    }
    let pending = pending.map(|params| command_params(&name, state, params));
    let preview_op = preview_op.map(|params| command_params(&name, state, params));
    world.insert_resource(store);
    // The document command helpers borrow the panel through the same resource path as agents.
    if let Some(action) = clipboard_action {
        match super::clipboard::run(panel, world, action) {
            Ok(outcome) => {
                if let Some(text) = outcome.text {
                    ui.ctx().copy_text(text);
                }
            }
            Err(message) => {
                panel.last_call = Some(super::CallRecord::of(
                    "camera.clipboard",
                    super::LiveSource::Edit,
                    Err(reason_error("graph_clipboard_refused", message)),
                ))
            }
        }
    }
    if let Some(redo) = step {
        let result = super::button_step(panel, world, &name, redo);
        panel.last_call = Some(super::CallRecord::of(
            "camera.canvas",
            super::LiveSource::Edit,
            result,
        ));
    }
    if let Some(params) = legacy_op {
        let op = super::op_of(&params).map(str::to_owned);
        let result = op.and_then(|op| super::run_edit_op(panel, world, &name, &op, &params, None));
        panel.last_call = Some(super::CallRecord::of(
            "camera.canvas",
            super::LiveSource::Edit,
            result,
        ));
    }
    for (params, handler) in [
        (pending, edit_method as Handler),
        (preview_op, preview_method as Handler),
    ] {
        if let Some(params) = params {
            world.insert_resource(std::mem::take(panel));
            let result = handler(world, &params);
            *panel = world.remove_resource::<CameraPanel>().unwrap_or_default();
            panel.last_call = Some(super::CallRecord::of(
                "camera.canvas",
                super::LiveSource::Edit,
                result,
            ));
        }
    }
    super::canvas_overview::draw(ui, panel, world, &name);
    super::node_details(ui, panel, world, &name);
}

pub(super) fn pause_hidden(world: &mut World) {
    if let Some(mut store) = world.get_resource_mut::<Canvases>() {
        for state in store.0.values_mut() {
            state.preview.running = false;
            state.ready = false;
            state.rects.clear();
            state.rect = None;
        }
    }
}

pub(super) fn pump(world: &mut World) {
    let playing = super::play_running(world);
    let hidden = observed_visible(world) == Some(false)
        || world
            .get_resource::<CameraPanel>()
            .is_some_and(|panel| panel.tab != CameraTab::Graph);
    if let Some(mut store) = world.get_resource_mut::<Canvases>() {
        for state in store.0.values_mut() {
            if !playing {
                state.preview.entity = None;
            }
            if state.was_visible && (hidden || !state.visible_since_pump) {
                let steps = state.preview.steps;
                state.preview = Default::default();
                state.preview.steps = steps;
                state.was_visible = false;
                state.ready = false;
                state.rect = None;
                state.rects.clear();
            }
            state.visible_since_pump = false;
        }
    }
}

pub(crate) fn register_shapes(extension: &mut regia_agent::extension::AgentExtension) {
    extension.register_param_shape("editor.camera_canvas_edit", "op", json!({"type":"string", "enum":["asset_edit", "move_subtree", "select", "frame", "set_position", "set_collapsed", "reset_layout"]}));
    extension.register_param_shape("editor.camera_canvas_preview", "op", json!({"type":"string", "enum":["reset", "refresh_scene", "run", "pause", "step", "mode", "set_param", "set_var", "set_input"]}));
    for method in ["editor.camera_canvas_edit", "editor.camera_canvas_preview"] {
        extension.register_param_shape(method, "revision", json!({"type":"integer", "minimum":1}));
    }
    for param in ["path", "parent"] {
        extension.register_param_shape("editor.camera_canvas_edit", param, json!({"type":"array", "maxItems":64, "items":{"type":"integer", "minimum":0, "maximum":1_000_000}}));
    }
    extension.register_param_shape("editor.camera_canvas_edit", "position", json!({"type":"array", "minItems":2, "maxItems":2, "items":{"type":"number", "minimum":-1_000_000, "maximum":1_000_000}}));
    extension.register_param_shape(
        "editor.camera_canvas_edit",
        "index",
        json!({"type":"integer", "minimum":0}),
    );
    extension.register_param_shape(
        "editor.camera_canvas_preview",
        "seed",
        json!({"type":"integer", "minimum":0}),
    );
    extension.register_param_shape(
        "editor.camera_canvas_preview",
        "steps",
        json!({"type":"integer", "minimum":1, "maximum":600}),
    );
}

pub(super) fn reloaded(world: &mut World, name: &str) {
    if let Some(mut store) = world.get_resource_mut::<Canvases>() {
        store.0.remove(name);
    }
}

pub(super) fn clipboard_destination(
    world: &World,
    asset: &str,
    at: clip::Point,
) -> Option<super::clipboard::NodeKey> {
    let state = world.get_resource::<Canvases>()?.0.get(asset)?;
    let rig = state.last.rig_index(&state.rig)?;
    let nearest = state
        .projection
        .as_ref()?
        .ids
        .iter()
        .filter_map(|(path, id)| {
            let position = state.projection.as_ref()?.snarl.get_node_info(*id)?.pos;
            Some((path, position, (position.x - at[0]).hypot(position.y - at[1])))
        })
        .min_by(|a, b| a.2.total_cmp(&b.2));
    let Some((path, position, _)) = nearest else {
        return Some((rig, vec![0]));
    };
    let mut path = path.clone();
    if at[0] >= position.x + camera_graph::NODE_W * 0.5
        && let Some(index) = path.last_mut()
    {
        *index += 1;
    }
    Some((rig, path))
}

pub(super) fn overview(
    world: &mut World,
    name: &str,
) -> Option<(std::sync::Arc<camera_graph::RigGraph>, Option<TransitionKey>)> {
    let mut store = world.get_resource_mut::<Canvases>()?;
    let state = store.0.get_mut(name)?;
    state.project();
    Some((
        state.projection.as_ref()?.overview.clone(),
        state.transition.clone(),
    ))
}

pub(super) fn select_transition(world: &mut World, name: &str, selected: TransitionKey) {
    if let Some(mut store) = world.get_resource_mut::<Canvases>()
        && let Some(state) = store.0.get_mut(name)
    {
        state.transition = Some(selected);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camera_canvas_structural_sockets_cover_before_inside_after_and_refusal() {
        let mut asset = edit::new_asset("sockets");
        edit::add_node(&mut asset, "follow", &[], None, "Group").expect("group");
        let mut session = Session::new(asset, 1);
        session.project();
        let mut projection = session.projection.take().expect("projection");
        let source = projection.ids[&vec![0]];
        let sibling = projection.ids[&vec![1]];
        let group = projection.ids[&vec![4]];
        let mut selected = None;
        let mut rects = BTreeMap::new();
        let mut extents = BTreeMap::new();
        let mut pending = None;
        let mut refusal = None;
        let mut palette = false;
        let context = egui::Context::default();
        let mut viewer = Viewer {
            selected: &mut selected,
            rects: &mut rects,
            extents: &mut extents,
            transform: Default::default(),
            expected: None,
            place: None,
            moved: false,
            pending: &mut pending,
            refusal: &mut refusal,
            rig: "follow",
            tokens: crate::theme::ui_tokens(&context),
            palette: &mut palette,
            states: None,
        };
        assert_eq!(viewer.inputs(&projection.snarl[sibling]), 2);
        assert_eq!(viewer.inputs(&projection.snarl[group]), 3);
        let from = projection.snarl.out_pin(egui_snarl::OutPinId {
            node: source,
            output: 0,
        });
        for (node, input, parent, index) in [
            (sibling, 0, json!([]), 1),
            (sibling, 1, json!([]), 2),
            (group, 1, json!([4]), 0),
            (group, 2, json!([]), 5),
        ] {
            let to = projection.snarl.in_pin(egui_snarl::InPinId { node, input });
            viewer.connect(&from, &to, &mut projection.snarl);
            let command = viewer.pending.as_ref().expect("move request");
            assert_eq!(command["parent"], parent);
            assert_eq!(command["index"], index);
        }
        *viewer.pending = None;
        let derived = projection.snarl.out_pin(egui_snarl::OutPinId {
            node: group,
            output: 1,
        });
        let to = projection.snarl.in_pin(egui_snarl::InPinId {
            node: sibling,
            input: 0,
        });
        viewer.connect(&derived, &to, &mut projection.snarl);
        assert!(viewer.pending.is_none());
        assert_eq!(
            viewer
                .refusal
                .as_ref()
                .expect("visible refusal")
                .data
                .as_ref()
                .expect("reason")["reason"],
            "camera_canvas_bad_value"
        );
    }

    /// The live preview follows a driver of the asset on the page, not one of another asset.
    #[test]
    fn the_live_preview_picks_a_driver_of_the_shown_asset() {
        let mut world = World::new();
        let row = |world: &mut World, asset: &str| super::super::DriverRow {
            entity: world.spawn_empty().id(),
            name: asset.into(),
            asset: asset.into(),
            enabled: true,
            bound: true,
            primary: None,
        };
        let other = row(&mut world, "other");
        let first = row(&mut world, "player");
        let second = row(&mut world, "player");
        let (other_id, first_id, second_id) = (other.entity, first.entity, second.entity);
        let mut panel = CameraPanel {
            drivers: vec![other, first, second],
            selected_driver: Some(other_id),
            ..CameraPanel::default()
        };
        assert_eq!(live_driver_for(&panel, "player"), Some(first_id));
        panel.selected_driver = Some(second_id);
        assert_eq!(live_driver_for(&panel, "player"), Some(second_id));
        assert_eq!(live_driver_for(&panel, "nobody"), None);
    }
}
