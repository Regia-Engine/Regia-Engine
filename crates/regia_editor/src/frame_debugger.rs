// SPDX-License-Identifier: MPL-2.0
//! Frozen-frame inspection through public renderer APIs (ADR-7824, ADR-7860).
//!
//! The inspector keeps one capture in memory. Pass order, versioned inputs/outputs,
//! declared pipeline keys and aggregate counters come from the captured renderer.
//! Images are read-only copies: the extension checkpoints, plus each built-in pass's
//! shared-target outputs (`color`, `depth`, `output`) copied at its pass boundary for the
//! captured frame only. Pass-internal resources and copies over the capture's byte budget are
//! listed as not copied. No saved document or undo stack is changed.
//!
//! Draws (ADR-8224): the captured frame's draw records (`regia_render::DrawRecord`) are listed
//! under their pass. Selecting one (`editor.frame_draw`, the panel's draw list, Previous draw /
//! Next draw) shows its record and selects its entity in the Outliner.
//!
//! Partial images (ADR-12474, ADR-14117): a capture started with `replay` (one draw's stable
//! identity) replays that draw's pass up to and including it into a scratch target and copies
//! the result; the draw's row then carries the partial image. Replay is pass-specific: the depth
//! prepass and the forward pass's opaque draws replay on a single-sample, single-layer frame
//! (`replay_on_request`). A draw of any other pass, and a multisampled or layered frame, has no
//! partial image (`draw_replay_unsupported`). The pass output below the draw is still the image
//! after all of the pass's draws.

use std::collections::BTreeMap;
use std::sync::Arc;

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_render::PassDrawCounts;
use regia_render::frame_capture::{CapturedFrame, PassCaptureRequest};
use serde_json::{Value, json};

use crate::canvas_keys::{ListKeys, RowKey};
use crate::viewport_agent::Handler;

/// Where a capture is taken from (ADR-8224).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Source {
    /// The main viewport's active pane.
    #[default]
    Viewport,
    /// The separate play window of an in-process play session.
    PlayWindow,
    /// A separate process chosen in the Sessions list.
    Process,
    /// A remote instance chosen in the Sessions list.
    Remote,
}

impl Source {
    fn name(self) -> &'static str {
        match self {
            Self::Viewport => "viewport",
            Self::PlayWindow => "play_window",
            Self::Process => "process",
            Self::Remote => "remote",
        }
    }
}

/// Prepared frame summaries for Sessions instances. The editor reads one instead of opening a
/// socket on the UI thread. Tests and a worker fill it; an empty map is unreachable.
#[derive(Resource, Clone, Debug, Default)]
pub struct SessionCaptureInbox {
    /// Instance id to a JSON summary (`passes`, `draws`, `width`, `height`).
    pub by_instance: BTreeMap<String, Value>,
}

/// A play-window capture request in the play world (ADR-8224): [`sync_play_window`] puts it
/// there, and the play window's next render arms it.
#[derive(Resource, Clone)]
pub(crate) struct PlayCaptureRequest(PassCaptureRequest);

/// A play-window capture's outcome, left in the play world for [`sync_play_window`].
#[derive(Resource)]
struct PlayCaptureResult(Result<CapturedFrame, String>);

/// The frame debugger's transient view state. Absent means closed and idle.
#[derive(Resource, Default)]
pub struct FrameDebugger {
    /// Whether the floating inspector is visible.
    pub open: bool,
    pending: Option<usize>,
    capture: Option<Arc<CapturedFrame>>,
    selected: Option<usize>,
    keys: ListKeys,
    textures: BTreeMap<usize, egui::TextureHandle>,
    /// Preview of the selected draw's partial image, keyed by `(completed_capture, draw_index, identity)`.
    partial_texture: Option<(u64, usize, u64, egui::TextureHandle)>,
    last_action_frame: Option<u64>,
    last_toggle_frame: Option<u64>,
    error: Option<String>,
    completed: u64,
    /// The pass-boundary copies the pending or last capture asked for (ADR-7860).
    request: PassCaptureRequest,
    /// The selected draw record of the capture (ADR-8224).
    draw: Option<usize>,
    draw_keys: ListKeys,
    last_draw_frame: Option<u64>,
    /// Where the pending or last capture is taken from.
    source: Source,
    /// Summary stored for a process or remote source. Cleared when a viewport capture starts.
    remote_capture: Option<Value>,
}

fn error(code: &'static str, message: impl Into<String>) -> RpcError {
    RpcError {
        code: INVALID_PARAMS,
        message: message.into(),
        data: Some(json!({"code": code, "hint":"see book/agents/frame-debugger.md"})),
    }
}

/// Toggles the inspector without changing a capture or the document.
pub fn toggle(world: &mut World) -> bool {
    let mut state = world.get_resource_or_insert_with(FrameDebugger::default);
    state.open = !state.open;
    state.open
}

pub(crate) fn toggle_ui(world: &mut World, frame: u64) {
    let mut state = world.get_resource_or_insert_with(FrameDebugger::default);
    if state.last_toggle_frame != Some(frame) {
        state.last_toggle_frame = Some(frame);
        state.open = !state.open;
    }
}

/// Requests capture of the main viewport's active pane on its next render, with copies at
/// every built-in pass boundary under the default byte budget.
/// Repeated requests while pending are idempotent. A new request releases a frozen frame.
pub fn start(world: &mut World) {
    start_with(world, PassCaptureRequest::all());
}

/// [`start`] with the pass-boundary copies `request` names (ADR-7860). Only the captured frame
/// copies; live frames do no capture work.
pub fn start_with(world: &mut World, request: PassCaptureRequest) {
    start_from(world, request, Source::Viewport);
}

/// [`start_with`] for the separate play window of an in-process play session (ADR-8224): the
/// play window's next render is captured and frozen until Resume. Draws of a play-window capture
/// name play-world objects, so no entity of the edited level is resolved or selected for them.
///
/// # Errors
/// `capture_no_play_window` when no play window is open.
pub fn start_play_window(world: &mut World, request: PassCaptureRequest) -> Result<(), RpcError> {
    if !world
        .get_resource::<crate::play_window::PlayWindowStatus>()
        .is_some_and(|status| status.open)
    {
        return Err(error(
            "capture_no_play_window",
            "No play window is open; play in a separate window (in-process) first",
        ));
    }
    start_from(world, request, Source::PlayWindow);
    Ok(())
}

fn start_from(world: &mut World, request: PassCaptureRequest, source: Source) {
    if world
        .get_resource::<FrameDebugger>()
        .is_some_and(|s| s.pending.is_some())
    {
        return;
    }
    let pane = world
        .get_resource::<crate::views::ViewportLayout>()
        .map_or(0, |l| l.active);
    crate::render::release_frame_capture(world);
    let mut state = world.get_resource_or_insert_with(FrameDebugger::default);
    state.pending = Some(pane);
    state.capture = None;
    state.selected = None;
    state.keys = ListKeys::default();
    state.textures.clear();
    state.partial_texture = None;
    state.error = None;
    state.open = true;
    state.request = request;
    state.draw = None;
    state.draw_keys = ListKeys::default();
    state.source = source;
    state.remote_capture = None;
}

/// The pass-boundary request of the pending capture (`render.rs` arms it with the frame): a
/// play world's [`PlayCaptureRequest`], else the editor's.
pub(crate) fn pass_request(world: &World) -> PassCaptureRequest {
    if let Some(play) = world.get_resource::<PlayCaptureRequest>() {
        return play.0.clone();
    }
    world
        .get_resource::<FrameDebugger>()
        .map(|state| state.request.clone())
        .unwrap_or_default()
}

/// `world` is a play world whose play window is asked to capture its next frame (ADR-8224).
pub(crate) fn play_capture_requested(world: &World) -> bool {
    world.contains_resource::<PlayCaptureRequest>()
}

/// A finished capture: a play world keeps it for [`sync_play_window`], the editor completes it.
pub(crate) fn capture_complete(world: &mut World, capture: CapturedFrame) {
    if world.remove_resource::<PlayCaptureRequest>().is_some() {
        world.insert_resource(PlayCaptureResult(Ok(capture)));
    } else {
        complete(world, capture);
    }
}

/// A failed capture, kept like [`capture_complete`].
pub(crate) fn capture_failed(world: &mut World, message: String) {
    if world.remove_resource::<PlayCaptureRequest>().is_some() {
        world.insert_resource(PlayCaptureResult(Err(message)));
    } else {
        failed(world, message);
    }
}

/// Carries a play-window capture between the editor world `edit` and the in-process play world
/// `play` its play window renders (ADR-8224); the play window calls it once per rendered frame,
/// before the render. A finished capture comes back to the editor; a pending play-window
/// request goes to the play world (releasing the play window's previous frozen picture); with no
/// play-window capture pending or frozen, the play world holds no request and no frozen picture.
pub fn sync_play_window(edit: &mut World, play: &mut World) {
    let source = edit.get_resource::<FrameDebugger>().map(|state| state.source);
    let pending = edit
        .get_resource::<FrameDebugger>()
        .is_some_and(|state| state.pending.is_some());
    if let Some(PlayCaptureResult(result)) = play.remove_resource::<PlayCaptureResult>() {
        match result {
            Ok(capture) if source == Some(Source::PlayWindow) && pending => complete(edit, capture),
            Err(message) if source == Some(Source::PlayWindow) && pending => failed(edit, message),
            // Resumed or replaced while the frame was in flight.
            _ => crate::render::release_frame_capture(play),
        }
    }
    let Some(state) = edit.get_resource::<FrameDebugger>() else {
        play.remove_resource::<PlayCaptureRequest>();
        crate::render::release_frame_capture(play);
        return;
    };
    let ours = state.source == Source::PlayWindow;
    if ours && state.pending.is_some() {
        if !play.contains_resource::<PlayCaptureRequest>() {
            let request = state.request.clone();
            crate::render::release_frame_capture(play);
            play.insert_resource(PlayCaptureRequest(request));
        }
    } else {
        play.remove_resource::<PlayCaptureRequest>();
        if !(ours && state.capture.is_some()) {
            crate::render::release_frame_capture(play);
        }
    }
}

/// Releases the kept frame and resumes live viewport rendering. Also cancels a pending request.
pub fn resume(world: &mut World) {
    crate::render::release_frame_capture(world);
    if let Some(mut state) = world.get_resource_mut::<FrameDebugger>() {
        state.pending = None;
        state.capture = None;
        state.selected = None;
        state.keys = ListKeys::default();
        state.textures.clear();
        state.partial_texture = None;
        state.error = None;
        state.draw = None;
        state.draw_keys = ListKeys::default();
        state.request.replay = None;
    }
}

pub(crate) fn pending(world: &World, pane: usize) -> bool {
    world
        .get_resource::<FrameDebugger>()
        .is_some_and(|s| s.source == Source::Viewport && s.pending == Some(pane))
}

pub(crate) fn complete(world: &mut World, mut capture: CapturedFrame) {
    if capture.draws.iter().any(|draw| draw.identity == 0) {
        regia_render::assign_draw_identities(&mut capture.draws);
    }
    let mut state = world.get_resource_or_insert_with(FrameDebugger::default);
    state.pending = None;
    state.selected = (!capture.graph.graph.order.is_empty()).then_some(0);
    state.draw = None;
    state.draw_keys = ListKeys::default();
    state.textures.clear();
    state.partial_texture = None;
    state.capture = Some(Arc::new(capture));
    state.completed += 1;
    state.error = None;
}

pub(crate) fn failed(world: &mut World, message: String) {
    let mut state = world.get_resource_or_insert_with(FrameDebugger::default);
    state.pending = None;
    state.partial_texture = None;
    state.request.replay = None;
    state.error = Some(message);
}

fn counts(capture: &CapturedFrame, name: &str) -> Option<PassDrawCounts> {
    match name {
        "shadows" => Some(capture.counts.shadow),
        "depth_prepass" => Some(capture.counts.depth_prepass),
        "forward" => Some(capture.counts.opaque.plus(capture.counts.translucent)),
        "visbuffer_resolve" => Some(capture.counts.visbuffer_resolve),
        _ => None,
    }
}

/// Counted draws for one graph pass row (ADR-11724): `FrameDrawCounts` folds `subsurface_draws`
/// into `opaque` and `oit_accum` into `translucent`. On captures with pass-copy draw records,
/// derive those two passes' counts from their recorded draws and subtract them from `forward` so
/// each recorded pass row reports its own draw count rather than `null` or double-counting.
fn pass_draw_count(capture: &CapturedFrame, name: &str) -> Option<u64> {
    let subsurface = capture
        .draws
        .iter()
        .filter(|draw| draw.pass == "subsurface_draws")
        .count() as u64;
    let oit = capture
        .draws
        .iter()
        .filter(|draw| draw.pass == "oit_accum")
        .count() as u64;
    match name {
        "shadows" => Some(capture.counts.shadow.draws),
        "depth_prepass" => Some(capture.counts.depth_prepass.draws),
        "visbuffer_resolve" => Some(capture.counts.visbuffer_resolve.draws),
        "forward" => {
            let opaque = capture.counts.opaque.draws;
            let translucent = capture.counts.translucent.draws;
            if capture.pass_copies {
                Some(opaque.saturating_sub(subsurface) + translucent.saturating_sub(oit))
            } else {
                Some(opaque + translucent)
            }
        }
        "subsurface_draws" if capture.pass_copies => Some(subsurface),
        "oit_accum" if capture.pass_copies => Some(oit),
        _ => None,
    }
}

fn target_indices(capture: &CapturedFrame, name: &str) -> Vec<usize> {
    capture
        .targets
        .iter()
        .enumerate()
        .filter_map(|(index, target)| (target.after_pass.as_deref() == Some(name)).then_some(index))
        .collect()
}

/// The capture's limitations, as stable codes.
fn limitations(capture: Option<&CapturedFrame>) -> Value {
    match capture {
        Some(c) if c.pass_copies && !c.draws.is_empty() => json!([
            "pass_internal_resources_not_copied",
            "draw_records_listed_passes_only",
            "draw_replay_pass_specific"
        ]),
        Some(c) if c.pass_copies => {
            json!(["pass_internal_resources_not_copied", "draw_details_not_recorded"])
        }
        _ => json!(["checkpoint_targets_only", "draw_details_not_recorded"]),
    }
}

/// Whether the graph pass `name` records its draws one by one (`regia_render::DRAW_RECORD_PASSES`).
fn records_draws(name: &str) -> bool {
    regia_render::DRAW_RECORD_PASSES
        .iter()
        .any(|(pass, _)| *pass == name)
}

/// Indices into the capture's draws of the draws of graph pass `name`, in recording order.
fn pass_draws(capture: &CapturedFrame, name: &str) -> Vec<usize> {
    capture
        .draws
        .iter()
        .enumerate()
        .filter_map(|(index, draw)| (draw.pass == name).then_some(index))
        .collect()
}

/// The live entity of a draw's object key in `world`: mesh entities extract with their
/// `Entity::to_bits` as the object key (ADR-8224). Keys of other objects (proxies, terrain, a
/// play world's entities) name no entity of the edited world.
fn object_entity(world: &World, object: u64) -> Option<Entity> {
    Entity::try_from_bits(object).filter(|entity| world.get_entity(*entity).is_ok())
}

/// One draw record as protocol JSON, with the entities its objects name in `world`.
fn draw_json(world: &World, capture: &CapturedFrame, index: usize) -> Value {
    let draw = &capture.draws[index];
    // A play-window capture's objects are the play world's: none names an edited entity.
    let edited = world
        .get_resource::<FrameDebugger>()
        .is_none_or(|state| state.source == Source::Viewport);
    let entities: Vec<u64> = draw
        .objects
        .iter()
        .filter(|_| edited)
        .filter_map(|object| object_entity(world, *object))
        .map(Entity::to_bits)
        .collect();
    let in_pass = capture.draws[..index]
        .iter()
        .filter(|d| d.pass == draw.pass)
        .count();
    let slot = draw.target_slot();
    let partial = capture.partial_image(index);
    json!({"index":index, "identity":draw.identity_hex(), "pass":draw.pass, "counted":draw.counted,
        "pass_index":capture.graph.graph.order.iter().position(|n| n == draw.pass),
        "draw_in_pass":in_pass, "draws_in_pass":capture.draws.iter().filter(|d| d.pass == draw.pass).count(),
        "pipeline":draw.pipeline, "mesh":draw.mesh, "material":draw.material, "objects":draw.objects,
        "entities":entities, "entity":entities.first(),
        "entity_name":entities.first().and_then(|bits| Entity::try_from_bits(*bits))
            .map(|entity| crate::outliner::display_name(world, entity)),
        "vertex_count":draw.vertex_count, "index_count":draw.index_count,
        "instance_count":draw.instance_count, "indirect":draw.indirect, "target":draw.target,
        "targets":draw.target_list(), "target_intermediate":slot.intermediate,
        "target_after_slot":slot.after_slot, "target_before_slot":slot.before_slot,
        "partial_image":partial.ok().map(partial_image_json),
        "partial_image_unavailable":partial.err()})
}

/// A partial image's description, without its pixels.
fn partial_image_json(image: &regia_render::frame_capture::CapturedTarget) -> Value {
    json!({"pass":image.checkpoint, "resource":image.resource, "frame":image.frame,
        "width":image.size[0], "height":image.size[1], "format":format!("{:?}", image.format),
        "encoding":image.encoding})
}

/// The capture's single-draw replay (ADR-12474), or null when none was requested.
fn replay_json(capture: &CapturedFrame) -> Value {
    capture.replay.as_ref().map_or(Value::Null, |replay| {
        json!({"identity":format!("{:016x}", replay.identity), "draw":replay.draw,
            "unavailable":replay.unavailable,
            "width":replay.image.as_ref().map(|image| image.size[0]),
            "height":replay.image.as_ref().map(|image| image.size[1])})
    })
}

/// `target`'s pixels as a base64 PNG, or null without pixels.
fn target_png(target: &regia_render::frame_capture::CapturedTarget) -> Result<Option<String>, RpcError> {
    target
        .pixels
        .as_ref()
        .map(|pixels| {
            let image = egui::ColorImage::from_rgba_unmultiplied(
                [target.size[0] as usize, target.size[1] as usize],
                pixels,
            );
            crate::render::viewport_png_base64(&image).map_err(|m| error("frame_image_encode", m))
        })
        .transpose()
}

fn skipped_json(capture: &CapturedFrame, name: &str) -> Value {
    capture
        .skipped
        .iter()
        .filter(|skip| skip.pass == name)
        .map(|skip| json!({"pass":skip.pass, "resource":skip.resource, "reason":skip.reason}))
        .collect()
}

fn pass_json(capture: &CapturedFrame, index: usize) -> Value {
    let name = &capture.graph.graph.order[index];
    let mut row = pass_row(capture, index);
    let recorded = records_draws(name) && capture.pass_copies;
    row["draws"] = json!(pass_draws(capture, name));
    row["draw_details"] = json!(if recorded { "recorded" } else { "not_recorded" });
    let replayable = pass_draws(capture, name)
        .into_iter()
        .any(|draw| capture.replayable.iter().any(|range| range.contains(&draw)));
    row["partial_images"] = json!(if replayable {
        "replay_on_request"
    } else if recorded {
        "draw_replay_unsupported"
    } else {
        "no_draw_records"
    });
    row
}

fn pass_row(capture: &CapturedFrame, index: usize) -> Value {
    let name = &capture.graph.graph.order[index];
    let node = capture.graph.graph.nodes.iter().find(|n| &n.name == name);
    let recorded = capture.graph.dispatch.recorded.contains(&name.as_str())
        || capture.graph.extensions.iter().any(|p| {
            &p.name == name && p.last_frame.is_some() && p.last_frame == capture.graph.dispatch.last_frame
        });
    let timing: Vec<_> = capture
        .graph
        .gpu
        .node_passes()
        .into_iter()
        .filter(|p| p.node == name.as_str())
        .collect();
    let count = counts(capture, name);
    json!({ "index":index, "name":name, "recorded":recorded,
        "inputs": node.map(|n| &n.reads), "outputs":node.map(|n| &n.writes),
        "declared_pipelines":node.map(|n| &n.pipelines),
        "gpu_ms": (recorded && capture.graph.gpu_timing && !timing.is_empty()).then(|| timing.iter().map(|p| p.ms).sum::<f32>()),
        "draw_count":pass_draw_count(capture, name), "pipeline_switches":count.map(|c| c.pipeline_switches),
        "bind_group_switches":count.map(|c| c.bind_group_switches),
        "target_indices": target_indices(capture, name),
        "skipped": skipped_json(capture, name),
    })
}

/// Returns the state and captured graph rows without copying image pixels.
#[must_use]
pub fn state(world: &World) -> Value {
    let Some(view) = world.get_resource::<FrameDebugger>() else {
        return json!({"state":"idle", "open":false, "pane":null, "selected":null,
            "completed":0, "error":null, "passes":[], "frame":null, "recorded":null,
            "copies":0, "staging_bytes":0, "pass_copies":false, "skipped":[],
            "request":{"passes":[], "budget_bytes":regia_render::frame_capture::DEFAULT_PASS_CAPTURE_BYTES,
                "replay":null},
            "draws":[], "draw_selected":null, "replay":null, "source":"viewport",
            "limitations":limitations(None)});
    };
    let capture = view.capture.as_deref();
    let phase = if view.pending.is_some() {
        "pending"
    } else if capture.is_some() || view.remote_capture.is_some() {
        "frozen"
    } else if view.error.is_some() {
        "failed"
    } else {
        "idle"
    };
    let passes: Vec<_> = capture
        .map(|c| (0..c.graph.graph.order.len()).map(|i| pass_json(c, i)).collect())
        .unwrap_or_default();
    let mut value = json!({"state":phase, "open":view.open, "pane":view.pending, "selected":view.selected,
        "completed":view.completed, "error":view.error, "passes":passes,
        "frame": capture.and_then(|c| c.graph.dispatch.last_frame),
        "recorded":capture.map(|c| &c.graph.dispatch.recorded),
        "copies":capture.map_or(0, |c| c.copies), "staging_bytes":capture.map_or(0, |c| c.staging_bytes),
        "pass_copies":capture.is_some_and(|c| c.pass_copies),
        "skipped":capture.map(|c| c.skipped.iter()
            .map(|skip| json!({"pass":skip.pass, "resource":skip.resource, "reason":skip.reason}))
            .collect::<Vec<_>>()).unwrap_or_default(),
        "request":{"passes":view.request.passes, "budget_bytes":view.request.budget_bytes,
            "replay":view.request.replay.map(|identity| format!("{identity:016x}"))},
        "draws":capture.map(|c| (0..c.draws.len()).map(|i| draw_json(world, c, i)).collect::<Vec<_>>())
            .unwrap_or_default(),
        "draw_selected":view.draw, "replay":capture.map_or(Value::Null, replay_json),
        "source":view.source.name(),
        "limitations":limitations(capture)});
    if matches!(view.source, Source::Process | Source::Remote) {
        value["remote_capture"] = view.remote_capture.clone().unwrap_or(Value::Null);
    }
    value
}

/// The optional `passes` / `budget_bytes` / `replay` of a start request.
fn request_params(params: &Value) -> Result<PassCaptureRequest, RpcError> {
    let mut request = PassCaptureRequest::all();
    match params.get("passes") {
        None | Some(Value::Null) => {}
        Some(Value::Array(names)) => {
            for name in names {
                let name = name
                    .as_str()
                    .ok_or_else(|| error("capture_unknown_pass", "passes must be built-in pass names"))?;
                request.passes.push(name.to_string());
            }
        }
        Some(_) => {
            return Err(error(
                "capture_unknown_pass",
                "passes must be an array of built-in pass names",
            ));
        }
    }
    request
        .resolve()
        .map_err(|e| error(e.code(), format!("{e}; see render.graph steps for the names")))?;
    match params.get("budget_bytes") {
        None | Some(Value::Null) => {}
        Some(value) => {
            request.budget_bytes = value.as_u64().ok_or_else(|| {
                error(
                    "frame_capture_budget",
                    "budget_bytes must be a nonnegative integer",
                )
            })?;
        }
    }
    match params.get("replay") {
        None | Some(Value::Null) => {}
        Some(value) => {
            let identity = value
                .as_str()
                .and_then(regia_render::DrawRecord::parse_identity)
                .ok_or_else(|| {
                    error(
                        "frame_draw_identity",
                        "replay must be a 16-character lowercase hexadecimal draw identity",
                    )
                })?;
            request.replay = Some(identity);
        }
    }
    Ok(request)
}

/// Stores a prepared summary for the first profiler target, else the first selected instance.
/// Does not open a socket and does not arm a viewport capture.
fn start_session_capture(world: &mut World, source: Source) -> Result<(), RpcError> {
    let instance_id = {
        let Some(sessions) = world.get_resource::<crate::remote_sessions::RemoteSessions>() else {
            return Err(error("capture_no_session", "no profiling session is selected"));
        };
        sessions
            .effective_target_ids(crate::remote_sessions::ToolKind::Profiler)
            .into_iter()
            .next()
            .or_else(|| sessions.selected_ids().first().cloned())
            .ok_or_else(|| error("capture_no_session", "no profiling session is selected"))?
    };
    let summary = world
        .get_resource::<SessionCaptureInbox>()
        .and_then(|inbox| inbox.by_instance.get(&instance_id).cloned())
        .ok_or_else(|| {
            error(
                "capture_session_unreachable",
                "the selected session has no prepared frame summary",
            )
        })?;
    let mut state = world.get_resource_or_insert_with(FrameDebugger::default);
    state.pending = None;
    state.capture = None;
    state.selected = None;
    state.textures.clear();
    state.partial_texture = None;
    state.draw = None;
    state.draw_keys = ListKeys::default();
    state.request.replay = None;
    state.error = None;
    state.open = true;
    state.source = source;
    state.remote_capture = Some(summary);
    Ok(())
}

fn capture_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    match params.get("action").and_then(Value::as_str) {
        Some("start") => match params.get("source").map(|s| s.as_str()) {
            None | Some(Some("viewport")) => start_with(world, request_params(params)?),
            Some(Some("play_window")) => start_play_window(world, request_params(params)?)?,
            Some(Some("process")) => start_session_capture(world, Source::Process)?,
            Some(Some("remote")) => start_session_capture(world, Source::Remote)?,
            Some(_) => {
                return Err(error(
                    "frame_capture_action",
                    "source must be viewport, play_window, process, or remote",
                ));
            }
        },
        Some("resume") => resume(world),
        Some("state") => {}
        _ => {
            return Err(error(
                "frame_capture_action",
                "action must be start, state or resume",
            ));
        }
    }
    Ok(state(world))
}

fn select_pass(world: &mut World, index: usize) -> Result<Arc<CapturedFrame>, RpcError> {
    let mut state = world
        .get_resource_mut::<FrameDebugger>()
        .ok_or_else(|| error("frame_capture_missing", "Capture a frame first"))?;
    let capture = state
        .capture
        .clone()
        .ok_or_else(|| error("frame_capture_missing", "No completed capture"))?;
    if index >= capture.graph.graph.order.len() {
        return Err(error(
            "frame_pass_index",
            "Pass index is outside the captured graph",
        ));
    }
    state.selected = Some(index);
    let pass_name = capture.graph.graph.order[index].as_str();
    if state
        .draw
        .is_some_and(|draw_idx| capture.draws.get(draw_idx).is_none_or(|d| d.pass != pass_name))
    {
        state.draw = None;
        state.partial_texture = None;
    }
    Ok(capture)
}

fn pass_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let index = params
        .get("index")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| error("frame_pass_index", "index must be a nonnegative integer"))?;
    let capture = select_pass(world, index)?;
    let mut row = pass_json(&capture, index);
    let mut images = Vec::new();
    for i in target_indices(&capture, &capture.graph.graph.order[index]) {
        let target = &capture.targets[i];
        let png = target_png(target)?;
        images.push(
            json!({"checkpoint":target.checkpoint, "resource":target.resource, "version":target.version, "after_pass":target.after_pass, "frame":target.frame,
            "width":target.size[0], "height":target.size[1], "format":format!("{:?}", target.format),
            "encoding":target.encoding, "png_base64":png, "unavailable":target.unavailable}),
        );
    }
    let skipped = row["skipped"].as_array().is_some_and(|s| !s.is_empty());
    row["targets"] = json!(images);
    row["targets_unavailable"] = if !images.is_empty() {
        Value::Null
    } else if skipped {
        json!("pass_outputs_skipped")
    } else {
        json!("no_checkpoint_for_pass_output")
    };
    Ok(row)
}

/// Selects draw `index` of the capture (ADR-8224): its pass row becomes the selected pass, and
/// with `select_entity` the entity its first object names becomes the Outliner selection.
fn select_draw(world: &mut World, index: usize, select_entity: bool) -> Result<Value, RpcError> {
    let capture = world
        .get_resource::<FrameDebugger>()
        .ok_or_else(|| error("frame_capture_missing", "Capture a frame first"))?
        .capture
        .clone()
        .ok_or_else(|| error("frame_capture_missing", "No completed capture"))?;
    if index >= capture.draws.len() {
        return Err(error(
            "frame_draw_index",
            format!(
                "Draw index is outside the capture's {} recorded draws",
                capture.draws.len()
            ),
        ));
    }
    let mut row = draw_json(world, &capture, index);
    let pass = row["pass_index"].as_u64().and_then(|i| usize::try_from(i).ok());
    {
        let mut state = world.resource_mut::<FrameDebugger>();
        if state.draw != Some(index) {
            state.partial_texture = None;
        }
        state.draw = Some(index);
        if pass.is_some() {
            state.selected = pass;
        }
    }
    let entity = row["entity"].as_u64().and_then(Entity::try_from_bits);
    let selected = match entity {
        Some(entity) if select_entity => {
            world
                .get_resource_or_insert_with(crate::selection::Selection::default)
                .select(entity, crate::selection::SelectMode::Replace);
            Some(entity.to_bits())
        }
        _ => None,
    };
    row["selected_entity"] = json!(selected);
    row["pass_targets"] = json!(target_indices(&capture, capture.draws[index].pass));
    if let Ok(image) = capture.partial_image(index) {
        row["partial_image"]["png_base64"] = json!(target_png(image)?);
    }
    Ok(row)
}

/// Steps the selected draw by `delta` (Previous draw / Next draw), clamped to the capture.
fn step_draw(world: &mut World, delta: isize, select_entity: bool) -> Result<Value, RpcError> {
    let (current, len) = world
        .get_resource::<FrameDebugger>()
        .and_then(|state| Some((state.draw, state.capture.as_ref()?.draws.len())))
        .ok_or_else(|| error("frame_capture_missing", "Capture a frame first"))?;
    if len == 0 {
        return Err(error("frame_draw_index", "The capture recorded no draws"));
    }
    let next = match current {
        Some(at) => at.saturating_add_signed(delta).min(len - 1),
        None if delta < 0 => len - 1,
        None => 0,
    };
    select_draw(world, next, select_entity)
}

/// Selects the draw with stable 64-bit identity `identity` of the capture (ADR-11559).
fn select_draw_by_identity(
    world: &mut World,
    identity: &Value,
    select_entity: bool,
) -> Result<Value, RpcError> {
    let capture = world
        .get_resource::<FrameDebugger>()
        .ok_or_else(|| error("frame_capture_missing", "Capture a frame first"))?
        .capture
        .clone()
        .ok_or_else(|| error("frame_capture_missing", "No completed capture"))?;
    let parsed = identity
        .as_str()
        .and_then(regia_render::DrawRecord::parse_identity)
        .ok_or_else(|| {
            error(
                "frame_draw_identity",
                "identity must be a 16-character lowercase hexadecimal draw identity",
            )
        })?;
    let (index, _) = capture.draw_by_identity(parsed).ok_or_else(|| {
        error(
            "frame_draw_identity",
            format!("No recorded draw in this capture has identity `{parsed:016x}`"),
        )
    })?;
    select_draw(world, index, select_entity)
}

fn draw_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let select_entity = match params.get("select") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(select)) => *select,
        Some(_) => return Err(error("frame_draw_index", "select must be a boolean")),
    };
    match (params.get("index"), params.get("step"), params.get("identity")) {
        (Some(index), None, None) => {
            let index = index
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| error("frame_draw_index", "index must be a nonnegative integer"))?;
            select_draw(world, index, select_entity)
        }
        (None, Some(step), None) => {
            let delta = match step.as_str() {
                Some("next") => 1,
                Some("previous") => -1,
                _ => return Err(error("frame_draw_index", "step must be next or previous")),
            };
            step_draw(world, delta, select_entity)
        }
        (None, None, Some(identity)) => select_draw_by_identity(world, identity, select_entity),
        _ => Err(error(
            "frame_draw_index",
            "give one of index (a nonnegative integer), step (next or previous), or identity (16-char hex)",
        )),
    }
}

/// Editor protocol schemas and handlers (the extension dispatcher routes these methods).
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.frame_capture",
                tool: "frame_capture",
                description: "Capture the next active editor viewport frame, inspect its state, or resume live rendering.",
                params: &[
                    ParamSchema {
                        name: "action",
                        kind: "string",
                        required: true,
                        description: "start, state or resume.",
                    },
                    ParamSchema {
                        name: "passes",
                        kind: "array",
                        required: false,
                        description: "start: built-in pass names to copy after (render.graph steps); omitted or empty copies after every pass.",
                    },
                    ParamSchema {
                        name: "budget_bytes",
                        kind: "integer",
                        required: false,
                        description: "start: staging bytes the pass copies may use (default 268435456); copies over it are listed in skipped.",
                    },
                    ParamSchema {
                        name: "source",
                        kind: "string",
                        required: false,
                        description: "start: viewport (default, the main viewport's active pane), play_window (the in-process play window), process, or remote (a Sessions selection).",
                    },
                    ParamSchema {
                        name: "replay",
                        kind: "string",
                        required: false,
                        description: "start: a draw's 16-character hex identity (from a previous capture's draws) to replay alone; its row then carries a partial image when its pass replays draws.",
                    },
                ],
                result: "{ state, open, pane?, frame?, passes, recorded?, selected?, completed, copies, staging_bytes, pass_copies, skipped, request, draws, draw_selected?, replay?, source, limitations, error?, remote_capture? }",
                mutating: false,
                permission: Permission::Read,
            },
            capture_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.frame_pass",
                tool: "frame_pass",
                description: "Select a captured pass and read its copied outputs and checkpoint targets as PNG images.",
                params: &[ParamSchema {
                    name: "index",
                    kind: "number",
                    required: true,
                    description: "Zero-based index in editor.frame_capture state passes.",
                }],
                result: "{ index, name, recorded, inputs, outputs, declared_pipelines, gpu_ms?, draw_count?, pipeline_switches?, bind_group_switches?, draws, draw_details, partial_images, target_indices, skipped, targets, targets_unavailable? }",
                mutating: false,
                permission: Permission::Read,
            },
            pass_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.frame_draw",
                tool: "frame_draw",
                description: "Select a recorded draw of the captured frame (by index, step next/previous, or stable identity), read its record, and select its entity in the Outliner.",
                params: &[
                    ParamSchema {
                        name: "index",
                        kind: "integer",
                        required: false,
                        description: "Zero-based index in editor.frame_capture state draws (give index, step or identity).",
                    },
                    ParamSchema {
                        name: "step",
                        kind: "string",
                        required: false,
                        description: "next or previous: moves from the selected draw (give index, step or identity).",
                    },
                    ParamSchema {
                        name: "identity",
                        kind: "string",
                        required: false,
                        description: "16-character lowercase hex stable draw identity from editor.frame_capture state draws (give index, step or identity).",
                    },
                    ParamSchema {
                        name: "select",
                        kind: "boolean",
                        required: false,
                        description: "Select the draw's entity in the Outliner (default true).",
                    },
                ],
                result: "{ index, identity, pass, counted, pass_index, draw_in_pass, draws_in_pass, pipeline, mesh, material, objects, entities, entity?, entity_name?, vertex_count?, index_count?, instance_count?, indirect, target, targets, target_intermediate, target_after_slot?, target_before_slot?, partial_image, partial_image_unavailable, selected_entity?, pass_targets }",
                mutating: false,
                permission: Permission::Read,
            },
            draw_method as Handler,
        ),
    ]
}

fn panel_ui(ui: &mut egui::Ui, world: &mut World) {
    let frame = ui.ctx().cumulative_frame_nr();
    let mut action = None;
    let mut play = false;
    ui.horizontal(|ui| {
        if crate::agent_parity::action_button(ui, &crate::agent_parity::FRAME_CAPTURE).clicked() {
            action = Some(true);
        }
        if crate::agent_parity::action_button(ui, &crate::agent_parity::FRAME_RESUME).clicked() {
            action = Some(false);
        }
        // The in-process play window is a capture source while it is open (ADR-8224).
        let play_open = world
            .get_resource::<crate::play_window::PlayWindowStatus>()
            .is_some_and(|status| status.open);
        if play_open
            && crate::agent_parity::action_button(ui, &crate::agent_parity::FRAME_CAPTURE_PLAY_WINDOW)
                .clicked()
        {
            play = true;
        }
    });
    if let Some(start_capture) = action.or(play.then_some(true)) {
        let mut view = world.get_resource_or_insert_with(FrameDebugger::default);
        if view.last_action_frame != Some(frame) {
            view.last_action_frame = Some(frame);
            if play {
                if let Err(err) = start_play_window(world, PassCaptureRequest::all()) {
                    world.resource_mut::<FrameDebugger>().error = Some(err.message);
                }
            } else if start_capture {
                start(world);
            } else {
                resume(world);
            }
        }
    }
    let (capture, activate) = {
        let mut view = world.get_resource_or_insert_with(FrameDebugger::default);
        if let Some(message) = &view.error {
            ui.label(message);
        }
        if view.pending.is_some() {
            ui.label(tr!(
                "ed-frame-debugger-waiting-for-the-next-viewport",
                "Waiting for the next viewport frame."
            ));
        }
        let Some(capture) = view.capture.clone() else {
            ui.label(tr!(
                "ed-frame-debugger-capture-a-frame-to-inspect",
                "Capture a frame to inspect its render passes."
            ));
            return;
        };
        ui.label(tr!(
            "ed-frame-debugger-viewport-frozen-resume-returns-to",
            "Viewport frozen. Resume returns to live rendering."
        ));
        let selected = view.selected;
        let events = crate::canvas_keys::list_rows(
            ui,
            "frame-debugger-passes",
            &mut view.keys,
            capture.graph.graph.order.len(),
            crate::canvas_keys::LIST_HEIGHT,
            selected,
            &|i| format!("Pass {i}: {}", capture.graph.graph.order[i]),
        );
        let activate = events.into_iter().find_map(|event| match event {
            RowKey::Activate(index) => Some(index),
            _ => None,
        });
        (capture, activate)
    };
    if let Some(index) = activate {
        let _ = select_pass(world, index);
    }
    let Some(index) = world.resource::<FrameDebugger>().selected else {
        return;
    };
    let row = pass_json(&capture, index);
    ui.strong(row["name"].as_str().unwrap_or_default());
    ui.label(tr!(
        "ed-frame-debugger-inputs",
        "Inputs: { $n }",
        n = row["inputs"]
    ));
    ui.label(tr!(
        "ed-frame-debugger-outputs",
        "Outputs: { $n }",
        n = row["outputs"]
    ));
    ui.label(tr!(
        "ed-frame-debugger-declared-pipeline-keys",
        "Declared pipeline keys: { $n }",
        n = row["declared_pipelines"]
    ));
    ui.label(tr!(
        "ed-frame-debugger-counted-draws-gpu-ms",
        "Counted draws: { $n } · GPU ms: { $n2 }",
        n = row["draw_count"],
        n2 = row["gpu_ms"]
    ));
    let name = &capture.graph.graph.order[index];
    draws_ui(ui, world, &capture, name, frame);
    if world.resource::<FrameDebugger>().capture.is_none() {
        return;
    }
    let mut view = world.resource_mut::<FrameDebugger>();
    let targets = target_indices(&capture, name);
    let skipped: Vec<_> = capture
        .skipped
        .iter()
        .filter(|skip| skip.pass == name.as_str())
        .collect();
    if targets.is_empty() && skipped.is_empty() {
        ui.label(tr!(
            "ed-frame-debugger-no-copied-output-or-checkpoint",
            "No copied output or checkpoint for this pass."
        ));
    }
    for skip in skipped {
        ui.label(tr!(
            "ed-frame-debugger-not-copied",
            "{ $resource }: not copied",
            resource = skip.resource
        ))
        .on_hover_text(tr!(
            "ed-frame-debugger-agent-reason",
            "Agent reason: { $reason }",
            reason = skip.reason
        ));
    }
    for i in targets {
        let target = &capture.targets[i];
        ui.label(tr!(
            "ed-frame-debugger-at",
            "{ $resource } at { $checkpoint } ({ $encoding })",
            resource = target.resource,
            checkpoint = target.checkpoint,
            encoding = target.encoding
        ));
        if let Some(pixels) = &target.pixels {
            let texture = view.textures.entry(i).or_insert_with(|| {
                ui.ctx().load_texture(
                    format!("frame-debugger-{i}"),
                    egui::ColorImage::from_rgba_unmultiplied(
                        [target.size[0] as usize, target.size[1] as usize],
                        pixels,
                    ),
                    egui::TextureOptions::NEAREST,
                )
            });
            ui.add(
                egui::Image::from_texture(&*texture)
                    .max_width(ui.available_width())
                    .alt_text(format!("{} preview at {}", target.resource, target.checkpoint)),
            );
        } else {
            ui.label(target.unavailable.unwrap_or("capture_unavailable"));
        }
    }
}

/// The selected pass's draws (ADR-8224): a keyboard list, Previous draw / Next draw, and the
/// selected draw's record. Activating a row or a step selects the draw's entity in the Outliner,
/// once per egui frame (`frame`).
fn draws_ui(ui: &mut egui::Ui, world: &mut World, capture: &CapturedFrame, name: &str, frame: u64) {
    if !(records_draws(name) && capture.pass_copies) {
        ui.label(tr!(
            "ed-frame-debugger-this-pass-s-draws-are",
            "This pass's draws are counted, not recorded one by one."
        ));
        return;
    }
    let draws = pass_draws(capture, name);
    ui.label(tr!(
        "ed-frame-debugger-draws",
        "Draws: { $len }",
        len = draws.len()
    ));
    let mut step = None;
    ui.horizontal(|ui| {
        if crate::agent_parity::action_button(ui, &crate::agent_parity::FRAME_DRAW_PREVIOUS).clicked() {
            step = Some(-1);
        }
        if crate::agent_parity::action_button(ui, &crate::agent_parity::FRAME_DRAW_NEXT).clicked() {
            step = Some(1);
        }
    });
    let activate = {
        let mut view = world.resource_mut::<FrameDebugger>();
        let selected = view.draw.and_then(|d| draws.iter().position(|&i| i == d));
        let events = crate::canvas_keys::list_rows(
            ui,
            "frame-debugger-draws",
            &mut view.draw_keys,
            draws.len(),
            crate::canvas_keys::LIST_HEIGHT,
            selected,
            &|row| {
                let draw = &capture.draws[draws[row]];
                format!("Draw {}: {} ({})", draws[row], draw.pipeline, draw.counted)
            },
        );
        events.into_iter().find_map(|event| match event {
            RowKey::Activate(row) => draws.get(row).copied(),
            _ => None,
        })
    };
    if step.is_some() || activate.is_some() {
        let fresh = {
            let mut view = world.resource_mut::<FrameDebugger>();
            if view.last_draw_frame == Some(frame) {
                false
            } else {
                view.last_draw_frame = Some(frame);
                true
            }
        };
        if fresh {
            let result = match (activate, step) {
                (Some(index), _) => select_draw(world, index, true),
                (None, Some(delta)) => step_draw(world, delta, true),
                (None, None) => Ok(Value::Null),
            };
            if let Err(err) = result {
                world.resource_mut::<FrameDebugger>().error = Some(err.message);
            }
        }
    }
    let Some(index) = world
        .resource::<FrameDebugger>()
        .draw
        .filter(|&d| capture.draws.get(d).is_some_and(|rec| rec.pass == name))
    else {
        world.resource_mut::<FrameDebugger>().partial_texture = None;
        ui.label(tr!(
            "ed-frame-debugger-select-a-draw-to-see",
            "Select a draw to see its record and its entity."
        ));
        return;
    };
    let row = draw_json(world, capture, index);
    ui.strong(tr!(
        "ed-frame-debugger-draw-of",
        "Draw { $index } of { $len }",
        index = index,
        len = capture.draws.len()
    ));
    ui.label(tr!(
        "ed-frame-debugger-identity",
        "Identity: { $id }",
        id = row["identity"].as_str().unwrap_or_default()
    ));
    ui.label(tr!(
        "ed-frame-debugger-pass",
        "Pass: { $n } ({ $n2 })",
        n = row["pass"],
        n2 = row["counted"]
    ));
    ui.label(tr!(
        "ed-frame-debugger-pipeline",
        "Pipeline: { $n }",
        n = row["pipeline"]
    ));
    ui.label(tr!(
        "ed-frame-debugger-mesh-material-objects",
        "Mesh: { $n } · Material: { $n2 } · Objects: { $n3 }",
        n = row["mesh"],
        n2 = row["material"],
        n3 = row["objects"]
    ));
    ui.label(tr!(
        "ed-frame-debugger-indices-vertices-instances-indirect",
        "Indices: { $n } · Vertices: { $n2 } · Instances: { $n3 } · Indirect: { $n4 }",
        n = row["index_count"],
        n2 = row["vertex_count"],
        n3 = row["instance_count"],
        n4 = row["indirect"]
    ));
    ui.label(tr!(
        "ed-frame-debugger-target",
        "Target: { $n }",
        n = row["target"]
    ));
    ui.label(tr!(
        "ed-frame-debugger-targets",
        "Targets: { $targets }",
        targets = row["targets"]
    ));
    match row["entity_name"].as_str() {
        Some(entity) => ui.label(tr!(
            "ed-frame-debugger-entity",
            "Entity: { $entity }",
            entity = entity
        )),
        None => ui.label(tr!(
            "ed-frame-debugger-entity-none-in-the-edited",
            "Entity: none in the edited level"
        )),
    };
    let identity = capture.draws[index].identity;
    let completed = world.resource::<FrameDebugger>().completed;
    match capture.partial_image(index) {
        Err("draw_replay_unsupported") => {
            world.resource_mut::<FrameDebugger>().partial_texture = None;
            ui.label(tr!("ed-frame-debugger-no-partial-image-this-pass", "No partial image: this pass does not replay its draws one by one; the pass output below is the image after all its draws."));
        }
        Err("draw_replay_not_requested") => {
            world.resource_mut::<FrameDebugger>().partial_texture = None;
            if let Some(code) = capture
                .replay
                .as_ref()
                .filter(|r| r.identity == identity)
                .and_then(|r| r.unavailable)
            {
                ui.label(tr!(
                    "ed-frame-debugger-partial-image-unavailable",
                    "Partial image unavailable: { $reason }",
                    reason = code
                ));
            } else {
                ui.label(tr!(
                    "ed-frame-debugger-replay-this-draw-explains",
                    "Replay this draw alone. The next capture shows the pass up to and including it."
                ));
            }
            replay_draw_button(ui, world, identity, frame);
        }
        Err(code) => {
            world.resource_mut::<FrameDebugger>().partial_texture = None;
            ui.label(tr!(
                "ed-frame-debugger-partial-image-unavailable",
                "Partial image unavailable: { $reason }",
                reason = code
            ));
        }
        Ok(image) => {
            ui.label(tr!(
                "ed-frame-debugger-partial-image",
                "Partial image ({ $resource }, { $encoding })",
                resource = image.resource,
                encoding = image.encoding
            ));
            if let Some(pixels) = image.pixels.as_deref() {
                let stale = world
                    .resource::<FrameDebugger>()
                    .partial_texture
                    .as_ref()
                    .is_none_or(|(cap, idx, cached, _)| {
                        *cap != completed || *idx != index || *cached != identity
                    });
                if stale {
                    let _span = tracing::info_span!("frame_debugger_partial_image").entered();
                    let handle = ui.ctx().load_texture(
                        format!("frame-debugger-partial-{completed}-{index}-{identity:016x}"),
                        egui::ColorImage::from_rgba_unmultiplied(
                            [image.size[0] as usize, image.size[1] as usize],
                            pixels,
                        ),
                        egui::TextureOptions::NEAREST,
                    );
                    world.resource_mut::<FrameDebugger>().partial_texture =
                        Some((completed, index, identity, handle));
                }
                if let Some(texture) = world
                    .resource::<FrameDebugger>()
                    .partial_texture
                    .as_ref()
                    .filter(|(cap, idx, cached, _)| *cap == completed && *idx == index && *cached == identity)
                    .map(|(_, _, _, texture)| texture.clone())
                {
                    // Focusable so Tab lands on the preview. The accessible name is the alt text.
                    ui.add(
                        egui::Image::from_texture(&texture)
                            .sense(egui::Sense::focusable_noninteractive())
                            .max_width(ui.available_width())
                            .alt_text(tr!(
                                "ed-frame-debugger-partial-image-preview",
                                "Partial image of this draw"
                            )),
                    );
                }
            } else {
                world.resource_mut::<FrameDebugger>().partial_texture = None;
                let code = image.unavailable.unwrap_or("capture_unavailable");
                ui.label(tr!(
                    "ed-frame-debugger-partial-image-unavailable",
                    "Partial image unavailable: { $reason }",
                    reason = code
                ));
            }
            replay_draw_button(ui, world, identity, frame);
        }
    }
}

/// Starts a capture that replays `identity`, once per egui frame. View state: not an undo command.
fn replay_draw_button(ui: &mut egui::Ui, world: &mut World, identity: u64, frame: u64) {
    if !crate::agent_parity::action_button(ui, &crate::agent_parity::FRAME_DRAW_REPLAY).clicked() {
        return;
    }
    let fresh = {
        let mut view = world.resource_mut::<FrameDebugger>();
        if view.last_action_frame == Some(frame) {
            false
        } else {
            view.last_action_frame = Some(frame);
            true
        }
    };
    if fresh {
        let (mut request, source) = {
            let view = world.resource::<FrameDebugger>();
            (view.request.clone(), view.source)
        };
        request.replay = Some(identity);
        match source {
            Source::Viewport => start_with(world, request),
            Source::PlayWindow => {
                if let Err(err) = start_play_window(world, request) {
                    world.resource_mut::<FrameDebugger>().error = Some(err.message);
                }
            }
            Source::Process | Source::Remote => {
                if let Err(err) = start_session_capture(world, source) {
                    world.resource_mut::<FrameDebugger>().error = Some(err.message);
                }
            }
        }
    }
}

/// Draws the inspector when open. Closed panels perform no graph reads or image work.
pub fn window(ctx: &egui::Context, world: &mut World) {
    let Some(state) = world.get_resource::<FrameDebugger>() else {
        return;
    };
    if !state.open {
        return;
    }
    let _span = tracing::info_span!("frame_debugger_panel").entered();
    let mut open = true;
    egui::Window::new(tr!("ed-frame-debugger-frame-debugger", "Frame Debugger"))
        .default_pos(crate::tool_windows::default_pos(ctx, "Frame Debugger"))
        .open(&mut open)
        .default_width(600.0)
        .vscroll(true)
        .show(ctx, |ui| panel_ui(ui, world));
    world.resource_mut::<FrameDebugger>().open = open;
}

#[cfg(test)]
mod tests {
    use regia_agent::extension::AgentExtension;
    use regia_ecs::prelude::*;
    use serde_json::{Value, json};

    #[test]
    fn frame_debugger_agent_surface_starts_pending_and_resumes() {
        let mut world = World::new();
        crate::agent_ext::install(&mut world);
        let extension = world.resource::<AgentExtension>().clone();
        let (_, capture) = extension
            .method("editor.frame_capture")
            .expect("frame capture route");
        let (_, pass) = extension.method("editor.frame_pass").expect("frame pass route");
        assert_eq!(
            capture(&mut world, &json!({"action":"state"})).expect("state")["state"],
            "idle"
        );
        assert_eq!(
            capture(&mut world, &json!({"action":"start"})).expect("start")["state"],
            "pending"
        );
        assert!(pass(&mut world, &json!({"index":0})).is_err());
        assert_eq!(
            capture(&mut world, &json!({"action":"resume"})).expect("resume")["state"],
            "idle"
        );
    }

    #[test]
    fn frame_debugger_base_has_no_gbuffer_albedo_target() {
        let report = regia_render::FrameRenderer::new().graph_report();
        assert!(report.graph.nodes.iter().any(|n| n.name == "forward"));
        assert!(
            !report
                .graph
                .nodes
                .iter()
                .flat_map(|n| &n.writes)
                .any(|name| name.contains("gbuffer"))
        );
        assert!(regia_render::DebugView::is_supported(
            regia_render::DebugViewMode::BaseColor
        ));
    }

    fn snapshot_fixture() -> regia_render::frame_capture::CapturedFrame {
        regia_render::frame_capture::CapturedFrame {
            graph: regia_render::FrameRenderer::new().graph_report(),
            counts: Default::default(),
            targets: Vec::new(),
            copies: 0,
            staging_bytes: 0,
            skipped: vec![regia_render::frame_capture::SkippedCopy {
                pass: "shadows",
                resource: "shadow_atlas",
                reason: "capture_internal",
            }],
            pass_copies: true,
            draws: Vec::new(),
            replay: None,
            replayable: Vec::new(),
        }
    }

    /// A capture whose forward pass recorded one opaque draw per entity of `objects` (their
    /// `to_bits` as object keys, as the extraction gives them), then one draw of a key that
    /// names no entity (an editor addition such as the backdrop sky).
    fn draw_fixture(objects: &[Entity]) -> regia_render::frame_capture::CapturedFrame {
        let mut capture = snapshot_fixture();
        for (i, entity) in objects.iter().enumerate() {
            capture.draws.push(regia_render::DrawRecord {
                pass: "forward",
                counted: "opaque",
                pipeline: "standard",
                mesh: Some(100 + i as u64),
                material: Some(200 + i as u64),
                objects: vec![entity.to_bits()],
                index_count: Some(6),
                instance_count: Some(1),
                target: "hdr_color",
                ..Default::default()
            });
        }
        capture.draws.push(regia_render::DrawRecord {
            pass: "forward",
            counted: "opaque",
            pipeline: "standard",
            objects: vec![0x5ce0_0000_0000_0001],
            index_count: Some(36),
            instance_count: Some(1),
            target: "hdr_color",
            ..Default::default()
        });
        capture
    }

    /// ADR-12474: a pass whose draws replay says `replay_on_request`; the replayed draw carries
    /// its partial image (metadata plus a PNG), another draw of the same pass says
    /// `draw_replay_not_requested`, and a draw outside the replayable range keeps
    /// `draw_replay_unsupported`.
    #[test]
    fn replayed_draw_carries_its_partial_image_and_the_others_name_why_not() {
        let mut world = World::new();
        let entities: Vec<Entity> = (0..3).map(|_| world.spawn_empty().id()).collect();
        let mut capture = draw_fixture(&entities);
        for (i, draw) in capture.draws.iter_mut().enumerate() {
            draw.identity = 0x1000 + i as u64;
        }
        capture.replayable.push(0..3);
        capture.replay = Some(regia_render::frame_capture::DrawReplay {
            identity: 0x1001,
            draw: Some(1),
            image: Some(regia_render::frame_capture::CapturedTarget {
                checkpoint: "forward",
                after_pass: Some("forward".into()),
                version: None,
                resource: "depth",
                frame: 7,
                size: [2, 2],
                format: wgpu::TextureFormat::Depth32Float,
                encoding: "depth_ramp",
                pixels: Some(vec![255; 16]),
                unavailable: None,
            }),
            unavailable: None,
        });
        super::complete(&mut world, capture);
        let state = super::state(&world);
        assert_eq!(state["replay"]["identity"], "0000000000001001");
        assert_eq!(state["replay"]["draw"], 1);
        assert_eq!(state["replay"]["unavailable"], Value::Null);
        assert_eq!(state["replay"]["width"], 2);
        let forward = forward_index(&world);
        assert_eq!(state["passes"][forward]["partial_images"], "replay_on_request");

        let picked = super::draw_method(&mut world, &json!({"index":1})).expect("draw 1");
        assert_eq!(picked["partial_image_unavailable"], Value::Null);
        let image = &picked["partial_image"];
        assert_eq!(image["resource"], "depth");
        assert_eq!(image["encoding"], "depth_ramp");
        assert_eq!(
            (image["width"].clone(), image["height"].clone()),
            (json!(2), json!(2))
        );
        assert!(
            image["png_base64"].as_str().is_some_and(|png| !png.is_empty()),
            "{image}"
        );
        let other = super::draw_method(&mut world, &json!({"index":0})).expect("draw 0");
        assert_eq!(other["partial_image"], Value::Null);
        assert_eq!(other["partial_image_unavailable"], "draw_replay_not_requested");
        let outside = super::draw_method(&mut world, &json!({"index":3})).expect("draw 3");
        assert_eq!(outside["partial_image_unavailable"], "draw_replay_unsupported");
    }

    fn forward_index(world: &World) -> usize {
        super::state(world)["passes"]
            .as_array()
            .and_then(|rows| rows.iter().position(|row| row["name"] == "forward"))
            .expect("forward row")
    }

    /// P-310 (ADR-8224): a capture of three mesh entities lists their three draws under the
    /// forward pass with the right entities; selecting a draw selects its entity in the Outliner;
    /// stepping moves through the draws and stops at the ends; a draw has no partial image.
    #[test]
    fn frame_debugger_lists_draws_under_their_pass_and_selecting_one_selects_its_entity() {
        let mut world = World::new();
        let entities: Vec<Entity> = (0..3).map(|_| world.spawn_empty().id()).collect();
        super::complete(&mut world, draw_fixture(&entities));
        let state = super::state(&world);
        let draws = state["draws"].as_array().expect("draws");
        assert_eq!(draws.len(), 4);
        for (i, entity) in entities.iter().enumerate() {
            assert_eq!(draws[i]["entity"], entity.to_bits(), "{}", draws[i]);
            assert_eq!(draws[i]["pass"], "forward");
            assert_eq!(draws[i]["counted"], "opaque");
            assert_eq!(draws[i]["draw_in_pass"], i);
        }
        assert_eq!(
            draws[3]["entity"],
            Value::Null,
            "an editor addition names no entity"
        );
        assert_eq!(
            state["limitations"],
            json!([
                "pass_internal_resources_not_copied",
                "draw_records_listed_passes_only",
                "draw_replay_pass_specific"
            ])
        );
        let forward = forward_index(&world);
        let row = &state["passes"][forward];
        assert_eq!(row["draws"], json!([0, 1, 2, 3]));
        assert_eq!(row["draw_details"], "recorded");
        assert_eq!(row["partial_images"], "draw_replay_unsupported");
        let shadows = state["passes"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["name"] == "shadows"))
            .expect("shadows");
        assert_eq!(shadows["draw_details"], "recorded");
        let post_stack = state["passes"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["name"] == "post_stack"))
            .expect("post_stack");
        assert_eq!(post_stack["draw_details"], "not_recorded");

        // Each draw has a stable 16-char hex identity and intermediate target metadata (ADR-11559).
        let id1 = draws[1]["identity"].as_str().expect("draw 1 identity");
        assert_eq!(id1.len(), 16);
        assert_eq!(draws[1]["targets"], json!(["hdr_color"]));
        assert_eq!(draws[1]["target_intermediate"], true);
        assert_eq!(draws[1]["target_after_slot"], Value::Null);
        assert_eq!(draws[1]["target_before_slot"], "before_blended");
        let by_id = super::draw_method(&mut world, &json!({"identity": id1})).expect("by identity");
        assert_eq!(by_id["index"], 1);
        assert_eq!(by_id["identity"], id1);
        assert_eq!(by_id["selected_entity"], entities[1].to_bits());
        let draw_contract = regia_agent::contract::contract("editor.frame_draw").expect("contract");
        for bad_id in [json!("not-hex"), json!("0000000000000001"), json!(42)] {
            let err = super::draw_method(&mut world, &json!({"identity": bad_id})).expect_err("bad id");
            let code = err.data.as_ref().expect("code")["code"].clone();
            assert_eq!(code, "frame_draw_identity", "{bad_id}");
            assert!(draw_contract.errors.contains(&"frame_draw_identity"));
        }

        let picked = super::draw_method(&mut world, &json!({"index":1})).expect("draw 1");
        assert_eq!(picked["selected_entity"], entities[1].to_bits());
        assert_eq!(picked["partial_image"], Value::Null);
        assert_eq!(picked["partial_image_unavailable"], "draw_replay_unsupported");
        assert_eq!(picked["pass_index"], forward);
        let selection = world.resource::<crate::selection::Selection>();
        assert_eq!(selection.primary(), Some(entities[1]));
        assert_eq!(super::state(&world)["draw_selected"], 1);
        assert_eq!(super::state(&world)["selected"], forward);
        // Step forward and back; the ends hold.
        let next = super::draw_method(&mut world, &json!({"step":"next"})).expect("next");
        assert_eq!(next["index"], 2);
        assert_eq!(
            world.resource::<crate::selection::Selection>().primary(),
            Some(entities[2])
        );
        super::draw_method(&mut world, &json!({"step":"next"})).expect("next");
        let last = super::draw_method(&mut world, &json!({"step":"next"})).expect("held");
        assert_eq!(last["index"], 3, "the last draw holds");
        assert_eq!(last["selected_entity"], Value::Null);
        assert_eq!(
            world.resource::<crate::selection::Selection>().primary(),
            Some(entities[2]),
            "a draw with no entity leaves the selection"
        );
        let back = super::draw_method(&mut world, &json!({"step":"previous"})).expect("previous");
        assert_eq!(back["index"], 2);
        // select: false reads the record only.
        let read = super::draw_method(&mut world, &json!({"index":0, "select":false})).expect("read");
        assert_eq!(read["selected_entity"], Value::Null);
        assert_eq!(
            world.resource::<crate::selection::Selection>().primary(),
            Some(entities[2])
        );
        // Contracted errors; a refused call changes nothing.
        let contract = regia_agent::contract::contract("editor.frame_draw").expect("contract");
        for params in [
            json!({"index":4}),
            json!({"index":-1}),
            json!({"index":"0"}),
            json!({}),
            json!({"step":"sideways"}),
            json!({"index":0, "step":"next"}),
            json!({"index":0, "select":"yes"}),
        ] {
            let err = super::draw_method(&mut world, &params).expect_err("refused");
            let code = err.data.as_ref().expect("code")["code"].clone();
            assert_eq!(code, "frame_draw_index", "{params}");
            assert!(contract.errors.contains(&"frame_draw_index"));
            assert_eq!(super::state(&world)["draw_selected"], 0, "{params}");
        }
        super::resume(&mut world);
        let err = super::draw_method(&mut world, &json!({"index":0})).expect_err("no capture");
        assert_eq!(err.data.as_ref().expect("code")["code"], "frame_capture_missing");
        assert!(contract.errors.contains(&"frame_capture_missing"));
        assert_eq!(super::state(&world)["draws"], json!([]));
    }

    /// P-310 item 3 (ADR-8224): with an in-process play window open, a play-window start is
    /// pending without arming the viewport; `sync_play_window` hands the request to the play
    /// world, the play world's finished capture comes back frozen into the editor (its draws name
    /// no edited entity), and Resume clears the play world's request. Without a play window the
    /// start is refused with `capture_no_play_window` and nothing is armed.
    #[test]
    fn frame_debugger_play_window_capture_crosses_from_the_play_world() {
        let mut edit = World::new();
        let mut play = World::new();
        let err = super::capture_method(&mut edit, &json!({"action":"start", "source":"play_window"}))
            .expect_err("no play window");
        assert_eq!(err.data.as_ref().expect("code")["code"], "capture_no_play_window");
        assert!(
            regia_agent::contract::contract("editor.frame_capture")
                .expect("contract")
                .errors
                .contains(&"capture_no_play_window")
        );
        assert_eq!(super::state(&edit)["state"], "idle");
        let err = super::capture_method(&mut edit, &json!({"action":"start", "source":"window"}))
            .expect_err("bad source");
        assert_eq!(err.data.as_ref().expect("code")["code"], "frame_capture_action");
        edit.insert_resource(crate::play_window::PlayWindowStatus {
            open: true,
            ..Default::default()
        });
        let state = super::capture_method(&mut edit, &json!({"action":"start", "source":"play_window"}))
            .expect("start");
        assert_eq!(state["state"], "pending");
        assert_eq!(state["source"], "play_window");
        assert!(!super::pending(&edit, 0), "the viewport is not armed");
        super::sync_play_window(&mut edit, &mut play);
        assert!(super::play_capture_requested(&play));
        assert_eq!(super::pass_request(&play), super::pass_request(&edit));
        // The play window's render finishes the capture in the play world.
        let entities: Vec<Entity> = (0..3).map(|_| play.spawn_empty().id()).collect();
        super::capture_complete(&mut play, draw_fixture(&entities));
        assert!(!super::play_capture_requested(&play));
        assert!(!play.contains_resource::<super::FrameDebugger>());
        super::sync_play_window(&mut edit, &mut play);
        let state = super::state(&edit);
        assert_eq!(state["state"], "frozen");
        assert_eq!(state["draws"].as_array().map(Vec::len), Some(4));
        for draw in state["draws"].as_array().expect("draws") {
            assert_eq!(
                draw["entity"],
                Value::Null,
                "play-world objects name no edited entity"
            );
        }
        let picked = super::draw_method(&mut edit, &json!({"index":0})).expect("draw");
        assert_eq!(picked["selected_entity"], Value::Null);
        // Frozen: the play world gets no new request.
        super::sync_play_window(&mut edit, &mut play);
        assert!(!super::play_capture_requested(&play));
        super::capture_method(&mut edit, &json!({"action":"resume"})).expect("resume");
        super::sync_play_window(&mut edit, &mut play);
        assert!(!super::play_capture_requested(&play));
        // A failed play-window capture reaches the editor as failed.
        super::capture_method(&mut edit, &json!({"action":"start", "source":"play_window"})).expect("start");
        super::sync_play_window(&mut edit, &mut play);
        super::capture_failed(&mut play, "Split-screen frame capture is not supported".into());
        super::sync_play_window(&mut edit, &mut play);
        assert_eq!(super::state(&edit)["state"], "failed");
    }

    /// The draw list and Previous/Next draw are keyboard operable at every UI scale: Tab reaches
    /// Next draw and Enter selects the first draw's entity; Tab reaches a draw row, Down moves
    /// to the next row and Enter selects that draw and its entity. No widget is unnamed.
    #[test]
    fn frame_debugger_draws_keyboard_next_and_row_activation_at_ui_scales() {
        use crate::canvas_keys::test_input::{frame, key, tab_to};
        for scale in [1.0, 1.5, 2.0] {
            let ctx = egui::Context::default();
            ctx.set_zoom_factor(scale);
            let mut world = World::new();
            let entities: Vec<Entity> = (0..3).map(|_| world.spawn_empty().id()).collect();
            super::complete(&mut world, draw_fixture(&entities));
            let forward = forward_index(&world);
            super::select_pass(&mut world, forward).expect("forward");
            let size = [1200.0, 2400.0];
            let drawn = frame(&ctx, size, vec![], |ui| super::panel_ui(ui, &mut world));
            assert!(
                crate::a11y_audit::unnamed_widgets(&drawn).is_empty(),
                "scale {scale}"
            );
            tab_to(&ctx, size, "Next draw", false, 40, |ui| {
                super::panel_ui(ui, &mut world)
            });
            frame(
                &ctx,
                size,
                vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
                |ui| super::panel_ui(ui, &mut world),
            );
            assert_eq!(super::state(&world)["draw_selected"], 0, "scale {scale}");
            assert_eq!(
                world.resource::<crate::selection::Selection>().primary(),
                Some(entities[0]),
                "scale {scale}"
            );
            tab_to(&ctx, size, "Draw 0: standard (opaque)", false, 40, |ui| {
                super::panel_ui(ui, &mut world)
            });
            frame(
                &ctx,
                size,
                vec![key(egui::Key::ArrowDown, egui::Modifiers::NONE)],
                |ui| super::panel_ui(ui, &mut world),
            );
            frame(&ctx, size, vec![], |ui| super::panel_ui(ui, &mut world));
            frame(
                &ctx,
                size,
                vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
                |ui| super::panel_ui(ui, &mut world),
            );
            assert_eq!(super::state(&world)["draw_selected"], 1, "scale {scale}");
            assert_eq!(
                world.resource::<crate::selection::Selection>().primary(),
                Some(entities[1]),
                "scale {scale}"
            );
        }
    }

    #[test]
    fn resume_releases_the_partial_image_texture() {
        let ctx = egui::Context::default();
        let texture = ctx.load_texture(
            "partial-image-lifetime",
            egui::ColorImage::new([2, 2], vec![egui::Color32::WHITE; 4]),
            egui::TextureOptions::NEAREST,
        );
        let mut world = World::new();
        world.insert_resource(super::FrameDebugger {
            partial_texture: Some((1, 0, 0, texture)),
            ..Default::default()
        });
        super::resume(&mut world);
        assert!(world.resource::<super::FrameDebugger>().partial_texture.is_none());
    }

    /// Replay this draw is a keyboard control on a draw whose pass can replay it. Enter starts
    /// a capture whose `replay` is that draw's identity. The partial image, when the capture
    /// already holds one, is a named image in the same panel.
    #[test]
    fn frame_debugger_replay_this_draw_is_keyboard_reachable() {
        use crate::canvas_keys::test_input::{frame, key, tab_to};
        let ctx = egui::Context::default();
        ctx.set_zoom_factor(1.5);
        let mut world = World::new();
        let entities: Vec<Entity> = (0..3).map(|_| world.spawn_empty().id()).collect();
        let mut capture = draw_fixture(&entities);
        for (i, draw) in capture.draws.iter_mut().enumerate() {
            draw.identity = 0x2000 + i as u64;
        }
        capture.replayable.push(0..3);
        capture.replay = Some(regia_render::frame_capture::DrawReplay {
            identity: 0x2000,
            draw: Some(0),
            image: Some(regia_render::frame_capture::CapturedTarget {
                checkpoint: "forward",
                after_pass: Some("forward".into()),
                version: None,
                resource: "hdr_color",
                frame: 3,
                size: [2, 2],
                format: wgpu::TextureFormat::Rgba8Unorm,
                encoding: "display",
                pixels: Some(vec![
                    10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 1, 2, 3, 255,
                ]),
                unavailable: None,
            }),
            unavailable: None,
        });
        capture.targets.push(
            capture
                .replay
                .as_ref()
                .expect("replay")
                .image
                .as_ref()
                .expect("partial image")
                .clone(),
        );
        super::complete(&mut world, capture);
        super::select_draw(&mut world, 0, false).expect("draw");
        let identity = super::state(&world)["draws"][0]["identity"]
            .as_str()
            .expect("identity")
            .to_owned();
        let size = [1200.0, 2400.0];
        let drawn = frame(&ctx, size, vec![], |ui| super::panel_ui(ui, &mut world));
        assert!(crate::a11y_audit::unnamed_widgets(&drawn).is_empty());
        let texture_id = world
            .resource::<super::FrameDebugger>()
            .partial_texture
            .as_ref()
            .expect("partial texture")
            .3
            .id();
        for _ in 0..3 {
            frame(&ctx, size, vec![], |ui| super::panel_ui(ui, &mut world));
            assert_eq!(
                world
                    .resource::<super::FrameDebugger>()
                    .partial_texture
                    .as_ref()
                    .expect("cached texture")
                    .3
                    .id(),
                texture_id
            );
        }
        tab_to(&ctx, size, "Partial image of this draw", false, 80, |ui| {
            super::panel_ui(ui, &mut world)
        });
        tab_to(&ctx, size, "Replay this draw", false, 80, |ui| {
            super::panel_ui(ui, &mut world)
        });
        frame(
            &ctx,
            size,
            vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
            |ui| super::panel_ui(ui, &mut world),
        );
        let state = super::state(&world);
        assert_eq!(state["state"], "pending", "{state}");
        assert_eq!(state["request"]["replay"], identity, "{state}");
        let view = world.resource::<super::FrameDebugger>();
        assert!(view.partial_texture.is_none());
        assert!(
            view.textures.is_empty(),
            "the pending capture must not reuse old previews"
        );
    }

    fn check_play_window_replay_button(open: bool) {
        use crate::canvas_keys::test_input::{frame, key, tab_to};
        let ctx = egui::Context::default();
        let mut world = World::new();
        world.insert_resource(super::FrameDebugger {
            source: super::Source::PlayWindow,
            ..Default::default()
        });
        world.insert_resource(crate::play_window::PlayWindowStatus {
            open,
            ..Default::default()
        });
        super::complete(&mut world, snapshot_fixture());
        let size = [600.0, 200.0];
        frame(&ctx, size, vec![], |ui| {
            super::replay_draw_button(ui, &mut world, 1, 42)
        });
        tab_to(&ctx, size, "Replay this draw", false, 8, |ui| {
            super::replay_draw_button(ui, &mut world, 1, 42)
        });
        frame(
            &ctx,
            size,
            vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
            |ui| super::replay_draw_button(ui, &mut world, 1, 42),
        );
        let state = super::state(&world);
        assert_eq!(state["source"], "play_window", "{state}");
        assert!(!super::pending(&world, 0), "the viewport must not be armed");
        if open {
            assert_eq!(state["state"], "pending", "{state}");
            assert_eq!(state["request"]["replay"], "0000000000000001", "{state}");
            let mut play = World::new();
            super::sync_play_window(&mut world, &mut play);
            assert!(super::play_capture_requested(&play));
            assert_eq!(super::pass_request(&play).replay, Some(1));
        } else {
            assert_eq!(state["state"], "frozen", "{state}");
            assert!(
                state["error"]
                    .as_str()
                    .is_some_and(|message| message.contains("No play window")),
                "{state}"
            );
            assert_eq!(state["request"]["replay"], Value::Null);
        }
    }

    #[test]
    fn frame_debugger_replay_keeps_the_play_window_source() {
        check_play_window_replay_button(true);
    }

    #[test]
    fn frame_debugger_replay_retains_capture_when_the_play_window_closed() {
        check_play_window_replay_button(false);
    }

    #[test]
    fn frame_debugger_keyboard_capture_select_resume_at_ui_scales() {
        use crate::canvas_keys::test_input::{frame, key, tab_to};
        for scale in [1.0, 1.5, 2.0] {
            let ctx = egui::Context::default();
            ctx.set_zoom_factor(scale);
            let mut world = World::new();
            let size = [1200.0, 1000.0];
            let accessible = frame(&ctx, size, vec![], |ui| super::panel_ui(ui, &mut world));
            assert!(crate::a11y_audit::unnamed_widgets(&accessible).is_empty());
            tab_to(&ctx, size, "Capture frame", false, 8, |ui| {
                super::panel_ui(ui, &mut world)
            });
            frame(
                &ctx,
                size,
                vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
                |ui| super::panel_ui(ui, &mut world),
            );
            assert_eq!(super::state(&world)["state"], "pending", "scale {scale}");
            let capture = snapshot_fixture();
            let name = format!("Pass 0: {}", capture.graph.graph.order[0]);
            super::complete(&mut world, capture);
            frame(&ctx, size, vec![], |ui| super::panel_ui(ui, &mut world));
            tab_to(&ctx, size, &name, false, 12, |ui| super::panel_ui(ui, &mut world));
            frame(
                &ctx,
                size,
                vec![key(egui::Key::ArrowDown, egui::Modifiers::NONE)],
                |ui| super::panel_ui(ui, &mut world),
            );
            frame(&ctx, size, vec![], |ui| super::panel_ui(ui, &mut world));
            frame(
                &ctx,
                size,
                vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
                |ui| super::panel_ui(ui, &mut world),
            );
            assert_eq!(super::state(&world)["selected"], 1, "scale {scale}");
            tab_to(&ctx, size, "Resume", true, 12, |ui| {
                super::panel_ui(ui, &mut world)
            });
            frame(
                &ctx,
                size,
                vec![key(egui::Key::Space, egui::Modifiers::NONE)],
                |ui| super::panel_ui(ui, &mut world),
            );
            assert_eq!(super::state(&world)["state"], "idle", "scale {scale}");
        }
    }

    #[test]
    fn frame_debugger_start_takes_a_pass_list_and_budget_and_lists_skipped_outputs() {
        let mut world = World::new();
        let state = super::capture_method(
            &mut world,
            &json!({"action":"start", "passes":["forward"], "budget_bytes":4096}),
        )
        .expect("start");
        assert_eq!(state["state"], "pending");
        assert_eq!(state["request"]["passes"], json!(["forward"]));
        assert_eq!(state["request"]["budget_bytes"], 4096);
        assert_eq!(super::pass_request(&world).passes, vec!["forward".to_string()]);
        super::resume(&mut world);
        // A plain start asks for every pass under the default budget.
        super::capture_method(&mut world, &json!({"action":"start"})).expect("start");
        assert_eq!(
            super::pass_request(&world),
            regia_render::frame_capture::PassCaptureRequest::all()
        );
        super::resume(&mut world);
        let contract = regia_agent::contract::contract("editor.frame_capture").expect("contract");
        for (params, code) in [
            (
                json!({"action":"start", "passes":["gbuffer"]}),
                "capture_unknown_pass",
            ),
            (
                json!({"action":"start", "passes":"forward"}),
                "capture_unknown_pass",
            ),
            (json!({"action":"start", "passes":[3]}), "capture_unknown_pass"),
            (
                json!({"action":"start", "budget_bytes":-1}),
                "frame_capture_budget",
            ),
            (
                json!({"action":"start", "budget_bytes":1.5}),
                "frame_capture_budget",
            ),
        ] {
            let err = super::capture_method(&mut world, &params).expect_err("refused");
            assert_eq!(err.data.as_ref().expect("code")["code"], code, "{params}");
            assert!(contract.errors.contains(&code), "{code} is in the contract");
            assert_eq!(
                super::state(&world)["state"],
                "idle",
                "a refused start arms nothing"
            );
        }
        super::complete(&mut world, snapshot_fixture());
        let state = super::state(&world);
        assert_eq!(state["pass_copies"], true);
        assert_eq!(
            state["limitations"],
            json!(["pass_internal_resources_not_copied", "draw_details_not_recorded"])
        );
        assert_eq!(state["skipped"][0]["reason"], "capture_internal");
        let shadows = state["passes"]
            .as_array()
            .and_then(|rows| rows.iter().position(|row| row["name"] == "shadows"))
            .expect("shadows row");
        let row = super::pass_method(&mut world, &json!({"index":shadows})).expect("pass");
        assert_eq!(row["skipped"][0]["resource"], "shadow_atlas");
        assert_eq!(row["targets_unavailable"], "pass_outputs_skipped");
        assert!(
            regia_agent::contract::contract("editor.frame_pass")
                .expect("contract")
                .errors
                .contains(&"frame_pass_index")
        );
    }

    #[test]
    fn frame_debugger_double_ui_pass_does_not_toggle_twice() {
        let mut world = World::new();
        super::toggle_ui(&mut world, 10);
        super::toggle_ui(&mut world, 10);
        assert_eq!(super::state(&world)["open"], true);
        super::toggle_ui(&mut world, 11);
        assert_eq!(super::state(&world)["open"], false);
    }

    #[test]
    fn frame_debugger_closed_and_idle_never_poll_the_renderer() {
        let ctx = egui::Context::default();
        let mut world = World::new();
        let before = regia_render::frame_path_counters();
        for _ in 0..64 {
            super::window(&ctx, &mut world);
        }
        assert!(!world.contains_resource::<super::FrameDebugger>());
        let after = regia_render::frame_path_counters().since(before);
        assert_eq!(
            (
                after.buffers,
                after.textures,
                after.submits,
                after.map_asyncs,
                after.blocking_polls
            ),
            (0, 0, 0, 0, 0)
        );
        super::start(&mut world);
        super::start(&mut world);
        assert_eq!(super::state(&world)["completed"], 0);
        super::resume(&mut world);
        assert!(!super::pending(&world, 0));
    }

    #[test]
    fn frame_debugger_invalid_parameters_are_contracted() {
        let mut world = World::new();
        for action in [json!(null), json!(3), json!("unknown")] {
            let err = super::capture_method(&mut world, &json!({"action":action})).expect_err("action");
            assert_eq!(err.data.as_ref().expect("code")["code"], "frame_capture_action");
            assert!(
                regia_agent::contract::contract("editor.frame_capture")
                    .expect("contract")
                    .errors
                    .contains(&"frame_capture_action")
            );
        }
        for index in [json!(-1), json!(0.5), json!("0"), json!(null)] {
            let err = super::pass_method(&mut world, &json!({"index":index})).expect_err("index");
            assert_eq!(err.data.as_ref().expect("code")["code"], "frame_pass_index");
        }
        assert!(
            regia_agent::contract::contract("editor.frame_pass")
                .expect("contract")
                .errors
                .contains(&"frame_pass_index")
        );
        let err = super::pass_method(&mut world, &json!({"index":0})).expect_err("missing");
        assert_eq!(err.data.as_ref().expect("code")["code"], "frame_capture_missing");
        assert!(
            regia_agent::contract::contract("editor.frame_pass")
                .expect("contract")
                .errors
                .contains(&"frame_capture_missing")
        );
        super::complete(&mut world, snapshot_fixture());
        let before = super::state(&world)["selected"].clone();
        assert!(super::pass_method(&mut world, &json!({"index":u64::MAX})).is_err());
        assert_eq!(super::state(&world)["selected"], before);
    }

    /// Regression (ADR-11724): `subsurface_draws` and `oit_accum` pass rows report their own
    /// draw counts rather than `null`, and `forward` excludes those draws from its `draw_count`.
    #[test]
    fn frame_debugger_subsurface_and_oit_pass_rows_report_their_draw_counts_outside_forward() {
        let mut capture = snapshot_fixture();
        // Matches FrameRenderer: subsurface tallies fold into `opaque`, OIT tallies into `translucent`.
        capture.counts.opaque.draws = 4;
        capture.counts.translucent.draws = 4;
        for i in 0..2u64 {
            capture.draws.push(regia_render::DrawRecord {
                pass: "subsurface_draws",
                counted: "opaque",
                pipeline: "subsurface",
                mesh: Some(10 + i),
                material: Some(20 + i),
                objects: vec![100 + i],
                index_count: Some(6),
                instance_count: Some(1),
                target: "hdr_color",
                targets: &["hdr_color", "subsurface_light", "subsurface_albedo", "depth"],
                ..Default::default()
            });
        }
        for i in 0..2u64 {
            capture.draws.push(regia_render::DrawRecord {
                pass: "forward",
                counted: "opaque",
                pipeline: "standard",
                mesh: Some(30 + i),
                material: Some(40 + i),
                objects: vec![200 + i],
                index_count: Some(6),
                instance_count: Some(1),
                target: "hdr_color",
                targets: &["hdr_color", "depth"],
                ..Default::default()
            });
        }
        for i in 0..3u64 {
            capture.draws.push(regia_render::DrawRecord {
                pass: "oit_accum",
                counted: "translucent",
                pipeline: "oit",
                mesh: Some(50 + i),
                material: Some(60 + i),
                objects: vec![300 + i],
                index_count: Some(6),
                instance_count: Some(1),
                target: "oit_accum",
                targets: &["oit_accum", "oit_revealage"],
                ..Default::default()
            });
        }
        capture.draws.push(regia_render::DrawRecord {
            pass: "forward",
            counted: "translucent",
            pipeline: "blend",
            mesh: Some(70),
            material: Some(80),
            objects: vec![400],
            index_count: Some(6),
            instance_count: Some(1),
            target: "hdr_color",
            targets: &["hdr_color"],
            ..Default::default()
        });

        let mut world = World::new();
        super::complete(&mut world, capture);
        let state = super::state(&world);
        let row = |name: &str| {
            state["passes"]
                .as_array()
                .expect("passes")
                .iter()
                .find(|r| r["name"] == name)
                .unwrap_or_else(|| panic!("missing pass row {name}"))
                .clone()
        };

        let sss = row("subsurface_draws");
        assert_eq!(sss["draw_details"], "recorded");
        assert_eq!(sss["draws"].as_array().map(Vec::len), Some(2));
        assert_eq!(sss["draw_count"], 2, "subsurface_draws row: {sss}");

        let oit = row("oit_accum");
        assert_eq!(oit["draw_details"], "recorded");
        assert_eq!(oit["draws"].as_array().map(Vec::len), Some(3));
        assert_eq!(oit["draw_count"], 3, "oit_accum row: {oit}");

        let forward = row("forward");
        assert_eq!(forward["draw_details"], "recorded");
        assert_eq!(forward["draws"].as_array().map(Vec::len), Some(3));
        assert_eq!(
            forward["draw_count"], 3,
            "forward row must exclude subsurface_draws and oit_accum draws: {forward}"
        );

        // Without pass copies (no per-draw records), subsurface_draws/oit_accum stay null and
        // forward retains the raw opaque + translucent tally.
        let mut checkpoint_only = snapshot_fixture();
        checkpoint_only.pass_copies = false;
        checkpoint_only.counts.opaque.draws = 4;
        checkpoint_only.counts.translucent.draws = 4;
        super::complete(&mut world, checkpoint_only);
        let state = super::state(&world);
        let row = |name: &str| {
            state["passes"]
                .as_array()
                .expect("passes")
                .iter()
                .find(|r| r["name"] == name)
                .unwrap_or_else(|| panic!("missing pass row {name}"))
                .clone()
        };
        assert_eq!(row("subsurface_draws")["draw_count"], Value::Null);
        assert_eq!(row("oit_accum")["draw_count"], Value::Null);
        assert_eq!(row("forward")["draw_count"], 8);
    }

    /// Regression (ADR-11724), lavapipe: a real renderer capture containing opaque, subsurface,
    /// and OIT draws reports matching per-pass `draw_count` and recorded draw list lengths on
    /// `subsurface_draws`, `oit_accum`, and `forward`.
    #[test]
    fn frame_debugger_real_subsurface_and_oit_capture_counts_match_recorded_draws() {
        use regia_render::frame_capture::{CaptureSession, PassCaptureRequest};
        use regia_render::{
            ALPHA_BLEND, DirectionalLightUniform, FrameQuality, FrameRenderer, LabMaterial, LabMesh,
            LabScene, LabVertex, PostSettings, RenderDevice, SubsurfaceFactors, SubsurfaceProfile,
        };
        let device = RenderDevice::shared_headless().expect("lavapipe device");
        let normal = [0.0, 0.0, 1.0];
        let tri = |x: f32, z: f32, material: usize| LabMesh {
            vertices: vec![
                LabVertex::from_pos_normal_uv([x - 0.35, -0.35, z], normal, [0.0, 0.0]),
                LabVertex::from_pos_normal_uv([x + 0.35, -0.35, z], normal, [1.0, 0.0]),
                LabVertex::from_pos_normal_uv([x, 0.35, z], normal, [0.5, 1.0]),
            ],
            indices: vec![0, 1, 2],
            material,
            ..LabMesh::unskinned()
        };
        let lab = LabScene {
            width: 64,
            height: 48,
            eye: [0.0, 0.0, 4.0],
            target: [0.0; 3],
            fov_y: 0.9,
            near: 0.1,
            far: 100.0,
            depth_prepass: true,
            directional_shadows: false,
            ibl: false,
            exposure_ev: 14.5,
            ambient_lux: 10_000.0,
            double_sided: true,
            post: Some(PostSettings {
                exposure_ev: 14.5,
                ..PostSettings::golden_deterministic()
            }),
            directional: DirectionalLightUniform::new([0.0, 0.0, -1.0], [1.0; 3], 5.0),
            local_lights: vec![],
            materials: vec![
                LabMaterial {
                    base_color: [0.6, 0.5, 0.4, 1.0],
                    ..Default::default()
                },
                LabMaterial {
                    base_color: [0.8, 0.6, 0.5, 1.0],
                    roughness: 1.0,
                    subsurface: SubsurfaceFactors::new(SubsurfaceProfile::Skin),
                    ..Default::default()
                },
                LabMaterial {
                    base_color: [0.1, 0.8, 0.2, 0.5],
                    alpha_mode: ALPHA_BLEND,
                    unlit: true,
                    ..Default::default()
                },
            ],
            meshes: vec![tri(-0.9, 0.0, 0), tri(0.0, 0.0, 1), tri(0.9, 0.3, 2)],
        };
        let quality = FrameQuality {
            subsurface_scattering: true,
            order_independent_transparency: true,
            specular_aa: false,
            ..FrameQuality::LAB
        };
        let scene = lab.as_frame_scene_with_quality(quality);
        // A warm queue started anywhere in the process defers the subsurface pipelines to its
        // workers, and a frame drawn before they are ready skips the pass. Waiting for them here
        // makes the capture hold every pass whatever other tests run beside this one.
        let _blocking = regia_render::pipeline_warm::blocking_scope();
        let mut renderer = FrameRenderer::new();
        for _ in 0..2 {
            renderer.render_offscreen(&device, &scene).expect("warm");
        }
        let session =
            CaptureSession::arm_with_passes(&mut renderer, &PassCaptureRequest::all()).expect("arm");
        renderer.render_offscreen(&device, &scene).expect("capture");
        assert_eq!(renderer.subsurface_stats().drawn, 1, "subsurface pass must draw");
        assert_eq!(renderer.oit_stats().drawn, 1, "oit pass must draw");
        let capture = session.finish(&mut renderer, &device).expect("finish");

        let mut world = World::new();
        super::complete(&mut world, capture);
        let state = super::state(&world);
        let row = |name: &str| {
            state["passes"]
                .as_array()
                .expect("passes")
                .iter()
                .find(|r| r["name"] == name)
                .unwrap_or_else(|| panic!("missing pass row {name}"))
                .clone()
        };

        for name in ["subsurface_draws", "oit_accum", "forward"] {
            let pass_row = row(name);
            let recorded_len = pass_row["draws"]
                .as_array()
                .unwrap_or_else(|| panic!("draws array missing on {name}: {pass_row}"))
                .len() as u64;
            assert_eq!(recorded_len, 1, "{name} expected 1 recorded draw: {pass_row}");
            assert_eq!(
                pass_row["draw_count"],
                json!(recorded_len),
                "{name} draw_count must match recorded draws: {pass_row}"
            );
        }
    }

    #[test]
    fn frame_capture_process_source_uses_the_session_inbox() {
        let mut world = World::new();
        let err = super::capture_method(&mut world, &json!({"action":"start", "source":"process"}))
            .expect_err("no session");
        assert_eq!(err.data.as_ref().expect("code")["code"], "capture_no_session");
        assert_eq!(super::state(&world)["source"], "viewport");
        assert!(super::state(&world).get("remote_capture").is_none());

        let mut sessions = crate::remote_sessions::RemoteSessions::default();
        let added = sessions.add_manual_address("127.0.0.1:9", None, Some("Local".into()), 0);
        let id = added.report.instance_id.clone();
        sessions
            .select_instances(std::slice::from_ref(&id))
            .expect("select");
        world.insert_resource(sessions);
        let err = super::capture_method(&mut world, &json!({"action":"start", "source":"remote"}))
            .expect_err("no summary");
        assert_eq!(
            err.data.as_ref().expect("code")["code"],
            "capture_session_unreachable"
        );
        assert_eq!(super::state(&world)["state"], "idle");

        world.insert_resource(super::SessionCaptureInbox {
            by_instance: [(
                id,
                json!({"passes":["color"], "draws":2, "width":64, "height":32, "source":"process"}),
            )]
            .into(),
        });
        let state = super::capture_method(&mut world, &json!({"action":"start", "source":"process"}))
            .expect("summary");
        assert_eq!(state["source"], "process");
        assert_eq!(state["state"], "frozen");
        assert_eq!(state["remote_capture"]["draws"], 2);
        assert_eq!(state["remote_capture"]["passes"][0], "color");
        assert!(super::state(&world).get("pending").is_none() || super::state(&world)["pane"].is_null());
    }

    #[test]
    fn kib_editor_notification_services_partial_replay_ui_isolates_selection_cancel_and_unavailable() {
        use crate::canvas_keys::test_input::frame;

        let has_label = |update: &egui::accesskit::TreeUpdate, needle: &str| {
            update.nodes.iter().any(|(_, n)| {
                n.label().is_some_and(|l| l.contains(needle)) || n.value().is_some_and(|v| v.contains(needle))
            })
        };

        let ctx = egui::Context::default();
        let mut world = World::new();
        let entities: Vec<Entity> = (0..3).map(|_| world.spawn_empty().id()).collect();
        let make_capture = |pixels: Option<Vec<u8>>, unavailable: Option<&'static str>| {
            let mut capture = draw_fixture(&entities);
            for (i, draw) in capture.draws.iter_mut().enumerate() {
                draw.identity = 0x3000 + i as u64;
            }
            capture.draws[0].pass = "depth_prepass";
            capture.draws[1].pass = "forward";
            capture.draws[2].pass = "forward";
            capture.replayable.push(0..2);
            capture.replay = Some(regia_render::frame_capture::DrawReplay {
                identity: 0x3000,
                draw: Some(0),
                image: Some(regia_render::frame_capture::CapturedTarget {
                    checkpoint: "depth_prepass",
                    after_pass: Some("depth_prepass".into()),
                    version: None,
                    resource: "depth",
                    frame: 3,
                    size: [2, 2],
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    encoding: "depth_ramp",
                    pixels,
                    unavailable,
                }),
                unavailable,
            });
            capture
        };

        let capture1 = make_capture(
            Some(vec![
                10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 1, 2, 3, 255,
            ]),
            None,
        );
        let forward_pass = capture1
            .graph
            .graph
            .order
            .iter()
            .position(|p| p == "forward")
            .expect("forward pass");
        super::complete(&mut world, capture1);
        super::select_draw(&mut world, 0, false).expect("select draw 0");
        let size = [1200.0, 2400.0];
        let drawn = frame(&ctx, size, vec![], |ui| super::panel_ui(ui, &mut world));
        assert!(
            has_label(&drawn, "Partial image of this draw"),
            "draw 0 partial image should render"
        );
        let first_completed = world.resource::<super::FrameDebugger>().completed;
        assert!(
            world
                .resource::<super::FrameDebugger>()
                .partial_texture
                .as_ref()
                .is_some_and(|(cap, idx, id, _)| *cap == first_completed && *idx == 0 && *id == 0x3000),
            "partial_texture must be keyed by (completed, draw_index, identity)"
        );

        // Switching to another pass must NOT display draw 0's partial image under that pass.
        super::select_pass(&mut world, forward_pass).expect("select forward");
        let drawn_forward = frame(&ctx, size, vec![], |ui| super::panel_ui(ui, &mut world));
        assert!(
            !has_label(&drawn_forward, "Partial image of this draw"),
            "selecting another pass must never show another draw's partial image"
        );
        assert!(world.resource::<super::FrameDebugger>().partial_texture.is_none());

        // Switching draw selection to an unrequested draw (draw 1) clears cached partial texture.
        super::select_draw(&mut world, 0, false).expect("reselect draw 0");
        let _ = frame(&ctx, size, vec![], |ui| super::panel_ui(ui, &mut world));
        assert!(world.resource::<super::FrameDebugger>().partial_texture.is_some());

        super::select_draw(&mut world, 1, false).expect("select draw 1");
        let drawn_unreq = frame(&ctx, size, vec![], |ui| super::panel_ui(ui, &mut world));
        assert!(
            !has_label(&drawn_unreq, "Partial image of this draw"),
            "unrequested draw must never show draw 0's partial image"
        );
        assert!(
            world.resource::<super::FrameDebugger>().partial_texture.is_none(),
            "switching away from a replayed draw must clear partial_texture"
        );

        // Switching draw selection to an unsupported draw (draw 2) never shows another draw's image.
        super::select_draw(&mut world, 2, false).expect("select draw 2");
        let drawn_unsup = frame(&ctx, size, vec![], |ui| super::panel_ui(ui, &mut world));
        assert!(!has_label(&drawn_unsup, "Partial image of this draw"));
        assert!(world.resource::<super::FrameDebugger>().partial_texture.is_none());

        // Stale cancel: start a replay capture, then resume -> pending, replay request, and partial texture all clear.
        let mut req = super::PassCaptureRequest::all();
        req.replay = Some(0x3001);
        super::start_with(&mut world, req);
        super::resume(&mut world);
        let st = super::state(&world);
        assert_eq!(st["state"], "idle");
        assert!(
            st["request"]["replay"].is_null(),
            "resume must clear stale replay request: {st}"
        );
        assert!(
            world.resource::<super::FrameDebugger>().partial_texture.is_none(),
            "resume must clear cached partial_texture"
        );

        // Unavailable capture with the SAME draw identity 0x3000 must never display a stale image.
        let capture2 = make_capture(None, Some("capture_budget"));
        super::complete(&mut world, capture2);
        super::select_draw(&mut world, 0, false).expect("select draw 0 in capture 2");
        let drawn_unavail = frame(&ctx, size, vec![], |ui| super::panel_ui(ui, &mut world));
        assert!(
            !has_label(&drawn_unavail, "Partial image of this draw"),
            "unavailable replay must never show a previous capture's partial image"
        );
        assert!(
            has_label(&drawn_unavail, "capture_budget"),
            "unavailable replay must show its reason"
        );
        assert!(world.resource::<super::FrameDebugger>().partial_texture.is_none());
    }
}
