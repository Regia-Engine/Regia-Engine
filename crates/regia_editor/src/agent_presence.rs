// SPDX-License-Identifier: MPL-2.0
//! Agent focus marker and the changes outline (spec 146 § 7, ADR-16516).
//!
//! The marker is view state on this machine: it is not written into a collaboration presence
//! packet. Touches come from the activity row (undo targets, audit entity params, and the
//! change-log entity). The current turn is drawn in `overlay.agent_presence`; earlier turns of
//! that session use the same hue at a lower alpha. `seeing.screenshot` reads the same ids from
//! [`regia_agent::AgentChangeOutline`].

use std::collections::{BTreeSet, VecDeque};

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::math::Vec3;
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::viewport::EditorCamera;
use crate::viewport_agent::Handler;
use crate::views::ViewportLayout;

/// How long the focus marker stays up after the last focus update, in milliseconds.
pub const FOCUS_HOLD_MS: u64 = 30_000;
/// Default marker radius, metres, when the caller omits `radius`.
pub const DEFAULT_FOCUS_RADIUS: f32 = 0.5;
/// Touches kept in memory. Older ones drop off the front.
const MAX_TOUCHES: usize = 4096;
/// Note text limit, in bytes (spec 146 § 7).
const MAX_NOTE_BYTES: usize = 128;

/// Whether the marker is still shown.
///
/// `updated_ms` is the last focus update and `now_ms` is the clock the caller supplies.
/// The marker is visible while `now_ms` is within [`FOCUS_HOLD_MS`] of that update.
#[must_use]
pub fn marker_visible(updated_ms: u64, now_ms: u64) -> bool {
    now_ms.saturating_sub(updated_ms) < FOCUS_HOLD_MS
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ScopeChoice {
    #[default]
    Unset,
    Turn,
    Session,
    Off,
}

impl ScopeChoice {
    fn as_str(self) -> &'static str {
        match self {
            Self::Unset | Self::Turn => "turn",
            Self::Session => "session",
            Self::Off => "off",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Follow {
    #[default]
    Off,
    Agent,
    Participant(u64),
}

#[derive(Clone, Debug)]
struct FocusMarker {
    entity: Option<u64>,
    position: Option<[f32; 3]>,
    radius: f32,
    note: String,
    updated_ms: u64,
}

#[derive(Clone, Copy, Debug)]
struct Touch {
    session: u64,
    turn: u64,
    entity: u64,
}

/// View-state for the focus marker, the changes outline and camera follow.
#[derive(Resource, Default)]
pub struct AgentPresence {
    focus: Option<FocusMarker>,
    scope: ScopeChoice,
    /// Hosted session last seen working, so the default outline stays on between its calls.
    tracked_hosted: Option<u64>,
    touches: VecDeque<Touch>,
    follow: Follow,
    /// Camera pose last written by follow. A different live camera stops follow.
    last_applied: Option<EditorCamera>,
    /// Test clock. Production reads the wall clock.
    now_override: Option<u64>,
    /// Session `editor.agent_changes_highlight` asked for. None uses the open turn.
    filter_session: Option<u64>,
}

impl AgentPresence {
    fn note(&mut self, entity: u64, session: u64, turn: u64) {
        if self
            .touches
            .iter()
            .any(|touch| touch.session == session && touch.turn == turn && touch.entity == entity)
        {
            return;
        }
        self.touches.push_back(Touch {
            session,
            turn,
            entity,
        });
        while self.touches.len() > MAX_TOUCHES {
            self.touches.pop_front();
        }
    }

    fn place(&mut self, marker: FocusMarker) {
        self.focus = Some(marker);
    }
}

fn presence_error(code: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, "See book/agents/agent-presence.md")
}

fn now_ms(presence: &AgentPresence) -> u64 {
    presence
        .now_override
        .unwrap_or_else(crate::history_author::now_unix_ms)
}

fn configured_name(world: &World) -> String {
    match crate::agent_sessions::commands(world) {
        Ok(list) => list
            .into_iter()
            .map(|command| command.name)
            .find(|name| !name.is_empty())
            .unwrap_or_else(|| "Agent".to_string()),
        Err(_) => "Agent".to_string(),
    }
}

fn active_turn_key(world: &World) -> Option<(u64, u64)> {
    if let Some(hosted) = world.get_resource::<crate::agent_turns::ActiveHostedCaller>() {
        let session = hosted.0.id;
        return crate::agent_turns::current_hosted_turn(world, session).map(|turn| (session, turn));
    }
    world
        .get_resource::<crate::agent_turns::AgentTurnBook>()
        .and_then(|book| book.external_current_turn().map(|turn| (0, turn)))
}

fn method_mutates(world: &World, method: &str) -> bool {
    world
        .get_resource::<regia_agent::extension::AgentExtension>()
        .and_then(|extension| extension.method(method))
        .is_some_and(|(schema, _)| schema.mutating)
}

/// Records entity ids from one successful agent call and moves the marker onto the last entity
/// of a mutating `editor.*` call.
pub fn note_agent_touch(world: &mut World, entities: &[u64], method: &str, outcome: &str) {
    if outcome != "ok" || entities.is_empty() {
        return;
    }
    if let Some(hosted) = world.get_resource::<crate::agent_turns::ActiveHostedCaller>() {
        let id = hosted.0.id;
        world
            .get_resource_or_insert_with(AgentPresence::default)
            .tracked_hosted = Some(id);
    }
    if let Some((session, turn)) = active_turn_key(world) {
        let mut state = world.get_resource_or_insert_with(AgentPresence::default);
        for bits in entities {
            state.note(*bits, session, turn);
        }
    }
    if method.starts_with("editor.")
        && method_mutates(world, method)
        && let Some(&bits) = entities.last()
        && crate::command::resolve_entity(world, bits).is_some()
    {
        let stamp = world
            .get_resource::<AgentPresence>()
            .map(now_ms)
            .unwrap_or_else(crate::history_author::now_unix_ms);
        let mut state = world.get_resource_or_insert_with(AgentPresence::default);
        let radius = state
            .focus
            .as_ref()
            .map(|focus| focus.radius)
            .unwrap_or(DEFAULT_FOCUS_RADIUS);
        let note = state
            .focus
            .as_ref()
            .map(|focus| focus.note.clone())
            .unwrap_or_default();
        state.place(FocusMarker {
            entity: Some(bits),
            position: None,
            radius,
            note,
            updated_ms: stamp,
        });
    }
    publish(world);
}

fn any_turn_open(world: &World, state: &AgentPresence) -> bool {
    if world
        .get_resource::<crate::agent_turns::AgentTurnBook>()
        .is_some_and(|book| book.external_current_turn().is_some())
    {
        return true;
    }
    if let Some(id) = state.tracked_hosted
        && (crate::agent_sessions::session_running(world, id)
            || world
                .get_resource::<crate::agent_turns::AgentTurnBook>()
                .is_some_and(|book| book.current_turn(id).is_some()))
    {
        return true;
    }
    world
        .get_resource::<crate::agent_turns::ActiveHostedCaller>()
        .is_some()
}

fn effective_scope(world: &World, state: &AgentPresence) -> ScopeChoice {
    match state.scope {
        ScopeChoice::Unset => {
            if any_turn_open(world, state) {
                ScopeChoice::Turn
            } else {
                ScopeChoice::Off
            }
        }
        other => other,
    }
}

fn selected_session(world: &World, state: &AgentPresence, requested: Option<u64>) -> u64 {
    if let Some(id) = requested {
        return id;
    }
    if world
        .get_resource::<crate::agent_turns::AgentTurnBook>()
        .is_some_and(|book| book.external_current_turn().is_some())
    {
        return 0;
    }
    if let Some(hosted) = world.get_resource::<crate::agent_turns::ActiveHostedCaller>() {
        return hosted.0.id;
    }
    if let Some(id) = state.tracked_hosted {
        return id;
    }
    state.touches.back().map(|touch| touch.session).unwrap_or(0)
}

fn display_turn(world: &World, state: &AgentPresence, session: u64) -> Option<u64> {
    if let Some(book) = world.get_resource::<crate::agent_turns::AgentTurnBook>() {
        if session == 0 {
            if let Some(id) = book.external_current_turn() {
                return Some(id);
            }
        } else if let Some(id) = book.current_turn(session) {
            return Some(id);
        }
    }
    state
        .touches
        .iter()
        .filter(|touch| touch.session == session)
        .map(|touch| touch.turn)
        .max()
}

fn entity_sets(
    state: &AgentPresence,
    session: u64,
    turn: Option<u64>,
    scope: ScopeChoice,
) -> (Vec<u64>, Vec<u64>) {
    if scope == ScopeChoice::Off {
        return (Vec::new(), Vec::new());
    }
    let mut current = BTreeSet::new();
    let mut earlier = BTreeSet::new();
    for touch in &state.touches {
        if touch.session != session {
            continue;
        }
        if Some(touch.turn) == turn {
            current.insert(touch.entity);
        } else if scope == ScopeChoice::Session {
            earlier.insert(touch.entity);
        }
    }
    for id in &current {
        earlier.remove(id);
    }
    (current.into_iter().collect(), earlier.into_iter().collect())
}

fn theme_colors(world: &World) -> ([u8; 4], [u8; 4]) {
    let color = crate::theme::tokens(world).overlay.agent_presence;
    let turn = [color.r(), color.g(), color.b(), color.a()];
    let earlier = [color.r(), color.g(), color.b(), 96];
    (turn, earlier)
}

fn publish(world: &mut World) {
    publish_from_state(world);
}

fn publish_from_state(world: &mut World) {
    let snapshot = world.get_resource::<AgentPresence>().map(|state| {
        let scope = effective_scope(world, state);
        let session = selected_session(world, state, state.filter_session);
        let turn = display_turn(world, state, session);
        let (turn_ids, earlier_ids) = entity_sets(state, session, turn, scope);
        (scope, turn_ids, earlier_ids)
    });
    let Some((scope, turn_ids, earlier_ids)) = snapshot else {
        world.insert_resource(regia_agent::AgentChangeOutline::default());
        return;
    };
    let (turn_color, earlier_color) = theme_colors(world);
    world.insert_resource(regia_agent::AgentChangeOutline {
        turn: turn_ids,
        earlier: earlier_ids,
        enabled: scope != ScopeChoice::Off,
        turn_color,
        earlier_color,
    });
}

/// Copies the outline into [`regia_agent::AgentChangeOutline`] and advances follow by one step.
pub fn tick(world: &mut World) {
    let _span = tracing::trace_span!(target: "regia_editor", "agent_presence").entered();
    publish_from_state(world);
    let follow = world
        .get_resource::<AgentPresence>()
        .map(|state| state.follow)
        .unwrap_or(Follow::Off);
    match follow {
        Follow::Off => {}
        Follow::Agent => frame_agent(world),
        Follow::Participant(id) => {
            if crate::collab::copy_participant_camera(world, id).is_err() {
                stop_following(world);
            } else {
                let camera = active_camera(world);
                if let Some(mut state) = world.get_resource_mut::<AgentPresence>() {
                    state.last_applied = Some(camera);
                }
            }
        }
    }
}

fn active_camera(world: &World) -> EditorCamera {
    let layout = world
        .get_resource::<ViewportLayout>()
        .cloned()
        .unwrap_or_default();
    let active = layout.active.min(3);
    layout.pane_camera(world, active).1
}

fn write_camera(world: &mut World, camera: EditorCamera) {
    let mut layout = world
        .get_resource::<ViewportLayout>()
        .cloned()
        .unwrap_or_default();
    let active = layout.active.min(3);
    layout.set_pane_camera(world, active, camera.clone());
    world.insert_resource(layout);
    if let Some(mut eases) = world.get_resource_mut::<crate::viewport_ops::CameraEases>() {
        eases.moves.remove(&crate::viewport_ops::MAIN_CAMERA);
        eases.moves.remove(&(0, active));
    }
    if let Some(mut state) = world.get_resource_mut::<AgentPresence>() {
        state.last_applied = Some(camera);
    }
}

fn focus_point(world: &World, marker: &FocusMarker) -> Option<(Vec3, f32)> {
    if let Some(bits) = marker.entity
        && let Some(entity) = crate::command::resolve_entity(world, bits)
        && let Some(position) = crate::viewport::world_position(world, entity)
    {
        return Some((position, marker.radius));
    }
    marker
        .position
        .map(|position| (Vec3::from(position), marker.radius))
}

fn frame_agent(world: &mut World) {
    let marker = world
        .get_resource::<AgentPresence>()
        .and_then(|state| state.focus.clone());
    let Some(marker) = marker else {
        return;
    };
    let Some((position, radius)) = focus_point(world, &marker) else {
        return;
    };
    let mut camera = active_camera(world);
    camera.target = position;
    let radius = radius.max(0.25);
    let half_fov = (camera.fov_deg.to_radians() * 0.5).max(0.05);
    camera.distance = (radius / half_fov.sin() * 1.1).clamp(0.5, 5000.0);
    write_camera(world, camera);
}

/// Stops follow when the live camera is no longer the pose follow wrote.
pub fn note_user_camera(world: &mut World) {
    let Some(last) = world.get_resource::<AgentPresence>().and_then(|state| {
        (state.follow != Follow::Off)
            .then(|| state.last_applied.clone())
            .flatten()
    }) else {
        return;
    };
    if active_camera(world) != last {
        stop_following(world);
    }
}

/// Stops camera follow. Idempotent.
pub fn stop_following(world: &mut World) {
    if let Some(mut state) = world.get_resource_mut::<AgentPresence>() {
        state.follow = Follow::Off;
        state.last_applied = None;
    }
}

/// Consumes Escape and stops follow while follow is on. Returns whether the key was taken,
/// so measure mode can keep Escape when nothing is being followed.
pub fn take_escape(ui: &egui::Ui, world: &mut World) -> bool {
    let following = world
        .get_resource::<AgentPresence>()
        .is_some_and(|state| state.follow != Follow::Off);
    if !following {
        return false;
    }
    if ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        stop_following(world);
        true
    } else {
        false
    }
}

/// Whether Show ▸ Agent changes is on (an explicit scope, or the default while a turn is open).
#[must_use]
pub fn highlight_menu_on(world: &World) -> bool {
    world
        .get_resource::<AgentPresence>()
        .is_some_and(|state| effective_scope(world, state) != ScopeChoice::Off)
        || world.get_resource::<AgentPresence>().is_none()
            && world
                .get_resource::<crate::agent_turns::AgentTurnBook>()
                .is_some_and(|book| book.external_current_turn().is_some())
}

/// Sets Show ▸ Agent changes on (`turn`) or off.
pub fn set_highlight_menu(world: &mut World, on: bool) {
    let scope = if on { "turn" } else { "off" };
    let _ = highlight(world, &json!({ "scope": scope }));
}

/// Whether a focus marker is stored.
#[must_use]
pub fn has_focus(world: &World) -> bool {
    world
        .get_resource::<AgentPresence>()
        .is_some_and(|state| state.focus.is_some())
}

/// Whether the viewport is following the agent or a collaborator.
#[must_use]
pub fn is_following(world: &World) -> bool {
    world
        .get_resource::<AgentPresence>()
        .is_some_and(|state| state.follow != Follow::Off)
}

/// Frames the agent focus until the user moves the camera, presses Esc, or stops.
pub fn follow_agent(world: &mut World) -> Result<Value, regia_agent::protocol::RpcError> {
    collab_follow(world, &json!({ "agent": true }))
}

/// Copies one accepted collaborator's camera until the user moves, presses Esc, or stops.
pub fn follow_participant(world: &mut World, id: u64) -> Result<Value, regia_agent::protocol::RpcError> {
    collab_follow(world, &json!({ "participant": id }))
}

/// Whether `bits` is in the published outline.
#[must_use]
pub fn entity_in_outline(world: &World, bits: u64) -> bool {
    world
        .get_resource::<regia_agent::AgentChangeOutline>()
        .is_some_and(|outline| {
            outline.enabled && (outline.turn.contains(&bits) || outline.earlier.contains(&bits))
        })
}

/// A dot beside an outliner row the current outline includes.
pub fn outliner_dot(ui: &mut egui::Ui, world: &World, entity: Entity) {
    if !entity_in_outline(world, entity.to_bits()) {
        return;
    }
    let color = crate::theme::tokens(world).overlay.agent_presence;
    let response = ui.label(egui::RichText::new("●").color(color));
    let _ = crate::a11y_audit::name(
        response,
        egui::WidgetType::Label,
        &tr!("ed-agent-presence-changed-by-agent", "Changed by the agent"),
    );
}

/// An activity-row dot for an entity in the outline.
pub fn activity_dot(ui: &mut egui::Ui, world: &World, bits: u64) {
    if !entity_in_outline(world, bits) {
        return;
    }
    let color = crate::theme::tokens(world).overlay.agent_presence;
    let response = ui.label(egui::RichText::new("●").color(color));
    let _ = crate::a11y_audit::name(
        response,
        egui::WidgetType::Label,
        &tr!("ed-agent-presence-changed-by-agent", "Changed by the agent"),
    );
}

fn marker_world(world: &World, marker: &FocusMarker) -> Option<Vec3> {
    focus_point(world, marker).map(|(position, _)| position)
}

/// Focus marker and change outlines for one pane, in the same line painter the collaborator
/// camera gizmo uses (`overlay.agent_presence`).
pub fn append_viewport_shapes(
    world: &World,
    view: &crate::views::ViewCamera,
    size: regia_core::math::Vec2,
    out: &mut Vec<crate::overlays::OverlayShape>,
) {
    let _span = tracing::trace_span!(target: "regia_editor", "agent_presence_shapes").entered();
    let tokens = crate::theme::tokens(world).overlay;
    let strong = tokens.agent_presence;
    let faint = egui::Color32::from_rgba_unmultiplied(strong.r(), strong.g(), strong.b(), 96);
    if let Some(outline) = world.get_resource::<regia_agent::AgentChangeOutline>()
        && outline.enabled
    {
        for bits in &outline.turn {
            push_box(world, view, size, *bits, strong, out);
        }
        for bits in &outline.earlier {
            push_box(world, view, size, *bits, faint, out);
        }
    }
    let Some(state) = world.get_resource::<AgentPresence>() else {
        return;
    };
    let Some(marker) = state.focus.as_ref() else {
        return;
    };
    if !marker_visible(marker.updated_ms, now_ms(state)) {
        return;
    }
    let Some(center) = marker_world(world, marker) else {
        return;
    };
    let name = configured_name(world);
    let label = if marker.note.is_empty() {
        name
    } else {
        format!("{name} — {}", marker.note)
    };
    let radius = marker.radius.max(0.05);
    crate::overlays::push_line(
        out,
        view,
        size,
        center - Vec3::X * radius,
        center + Vec3::X * radius,
        strong,
    );
    crate::overlays::push_line(
        out,
        view,
        size,
        center - Vec3::Y * radius,
        center + Vec3::Y * radius,
        strong,
    );
    crate::overlays::push_line(
        out,
        view,
        size,
        center - Vec3::Z * radius,
        center + Vec3::Z * radius,
        strong,
    );
    if let Some(at) = view.project(center + Vec3::Y * radius, size) {
        out.push(crate::overlays::OverlayShape::Text {
            at,
            text: label,
            color: strong,
        });
    }
}

fn push_box(
    world: &World,
    view: &crate::views::ViewCamera,
    size: regia_core::math::Vec2,
    bits: u64,
    color: egui::Color32,
    out: &mut Vec<crate::overlays::OverlayShape>,
) {
    let Some(entity) = crate::command::resolve_entity(world, bits) else {
        return;
    };
    let Some(center) = crate::viewport::world_position(world, entity) else {
        return;
    };
    const HALF: f32 = 0.5;
    let min = center - Vec3::splat(HALF);
    let max = center + Vec3::splat(HALF);
    let corner = |i: usize| {
        Vec3::new(
            if i & 1 == 0 { min.x } else { max.x },
            if i & 2 == 0 { min.y } else { max.y },
            if i & 4 == 0 { min.z } else { max.z },
        )
    };
    for i in 0..8usize {
        for bit in [1usize, 2, 4] {
            if i & bit == 0 {
                crate::overlays::push_line(out, view, size, corner(i), corner(i | bit), color);
            }
        }
    }
}

fn parse_position(value: &Value) -> Result<[f32; 3], RpcError> {
    let items = value
        .as_array()
        .filter(|items| items.len() == 3)
        .ok_or_else(|| presence_error("focus_bad_target", "`position` must be three finite numbers"))?;
    let mut out = [0.0; 3];
    for (index, item) in items.iter().enumerate() {
        let number = item
            .as_f64()
            .filter(|number| number.is_finite())
            .ok_or_else(|| presence_error("focus_bad_target", "`position` must be three finite numbers"))?;
        out[index] = number as f32;
    }
    Ok(out)
}

fn agent_focus(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if !params.is_object() {
        return Err(presence_error("focus_bad_target", "Expected an object"));
    }
    let entity = match params.get("entity") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .ok_or_else(|| presence_error("focus_bad_target", "`entity` must be an entity id"))?,
        ),
    };
    let position = match params.get("position") {
        None | Some(Value::Null) => None,
        Some(value) => Some(parse_position(value)?),
    };
    if entity.is_none() && position.is_none() {
        return Err(presence_error(
            "focus_bad_target",
            "Pass an entity id or a position",
        ));
    }
    if let Some(bits) = entity
        && crate::command::resolve_entity(world, bits).is_none()
    {
        return Err(presence_error(
            "focus_bad_target",
            "That entity is not in the level",
        ));
    }
    let radius = match params.get("radius") {
        None | Some(Value::Null) => DEFAULT_FOCUS_RADIUS,
        Some(value) => {
            let radius = value
                .as_f64()
                .filter(|radius| radius.is_finite() && *radius >= 0.0 && *radius <= 1.0e6)
                .ok_or_else(|| {
                    presence_error(
                        "focus_bad_target",
                        "`radius` must be a finite number from 0 to 1e6",
                    )
                })?;
            radius as f32
        }
    };
    let note = match params.get("note") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) if text.len() <= MAX_NOTE_BYTES && !text.chars().any(char::is_control) => {
            text.clone()
        }
        Some(_) => {
            return Err(presence_error(
                "focus_bad_target",
                "`note` must be at most 128 bytes and must not contain control characters",
            ));
        }
    };
    let stamp = world
        .get_resource::<AgentPresence>()
        .map(now_ms)
        .unwrap_or_else(crate::history_author::now_unix_ms);
    world
        .get_resource_or_insert_with(AgentPresence::default)
        .place(FocusMarker {
            entity,
            position,
            radius,
            note,
            updated_ms: stamp,
        });
    Ok(focus_value(world))
}

fn focus_value(world: &World) -> Value {
    let Some(state) = world.get_resource::<AgentPresence>() else {
        return json!({
            "applied": false,
            "name": configured_name(world),
            "entity": null,
            "position": null,
            "radius": null,
            "note": "",
            "visible": false,
        });
    };
    let Some(marker) = state.focus.as_ref() else {
        return json!({
            "applied": false,
            "name": configured_name(world),
            "entity": null,
            "position": null,
            "radius": null,
            "note": "",
            "visible": false,
        });
    };
    let visible = marker_visible(marker.updated_ms, now_ms(state));
    json!({
        "applied": false,
        "name": configured_name(world),
        "entity": marker.entity,
        "position": marker.position,
        "radius": marker.radius,
        "note": marker.note,
        "visible": visible,
    })
}

fn highlight(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let scope = match params.get("scope").and_then(Value::as_str) {
        Some("turn") => ScopeChoice::Turn,
        Some("session") => ScopeChoice::Session,
        Some("off") => ScopeChoice::Off,
        _ => {
            return Err(presence_error(
                "highlight_bad_scope",
                "`scope` must be \"turn\", \"session\" or \"off\"",
            ));
        }
    };
    let requested = match params.get("session") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .ok_or_else(|| presence_error("highlight_bad_scope", "`session` must be an integer"))?,
        ),
    };
    {
        let mut state = world.get_resource_or_insert_with(AgentPresence::default);
        state.scope = scope;
        state.filter_session = requested;
    }
    let (session, turn, entities, earlier) = {
        let state = world.resource::<AgentPresence>();
        let session = selected_session(world, state, state.filter_session);
        let turn = display_turn(world, state, session);
        let (entities, earlier) = entity_sets(state, session, turn, scope);
        (session, turn, entities, earlier)
    };
    publish_from_state(world);
    Ok(json!({
        "applied": false,
        "scope": scope.as_str(),
        "session": session,
        "turn": turn,
        "entities": entities,
        "earlier": earlier,
    }))
}

fn follow_mode(params: &Value) -> Result<FollowRequest, RpcError> {
    let stop = match params.get("stop") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(stop)) => *stop,
        Some(_) => return Err(presence_error("follow_bad_params", "`stop` must be a boolean")),
    };
    let agent = match params.get("agent") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(agent)) => *agent,
        Some(_) => return Err(presence_error("follow_bad_params", "`agent` must be a boolean")),
    };
    let participant = match params.get("participant") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .ok_or_else(|| presence_error("follow_bad_params", "`participant` must be an integer"))?,
        ),
    };
    let chosen = [stop, agent, participant.is_some()]
        .into_iter()
        .filter(|flag| *flag)
        .count();
    if chosen != 1 {
        return Err(presence_error(
            "follow_bad_params",
            "Pass exactly one of stop, agent or participant",
        ));
    }
    if stop {
        Ok(FollowRequest::Stop)
    } else if agent {
        Ok(FollowRequest::Agent)
    } else if let Some(id) = participant {
        Ok(FollowRequest::Participant(id))
    } else {
        Err(presence_error(
            "follow_bad_params",
            "Pass exactly one of stop, agent or participant",
        ))
    }
}

enum FollowRequest {
    Stop,
    Agent,
    Participant(u64),
}

pub(crate) fn collab_follow(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    match follow_mode(params)? {
        FollowRequest::Stop => stop_following(world),
        FollowRequest::Agent => {
            let ready = world
                .get_resource::<AgentPresence>()
                .is_some_and(|state| state.focus.is_some());
            if !ready {
                return Err(presence_error(
                    "follow_bad_params",
                    "Set a focus with editor.agent_focus before following the agent",
                ));
            }
            world.get_resource_or_insert_with(AgentPresence::default).follow = Follow::Agent;
            frame_agent(world);
        }
        FollowRequest::Participant(id) => {
            crate::collab::copy_participant_camera(world, id).map_err(|_| {
                presence_error(
                    "follow_unknown_participant",
                    "Follow requires a current accepted remote participant",
                )
            })?;
            let camera = active_camera(world);
            let mut state = world.get_resource_or_insert_with(AgentPresence::default);
            state.follow = Follow::Participant(id);
            state.last_applied = Some(camera);
        }
    }
    Ok(follow_value(world))
}

fn follow_value(world: &World) -> Value {
    let (following, participant) = match world.get_resource::<AgentPresence>().map(|state| state.follow) {
        Some(Follow::Agent) => ("agent", None),
        Some(Follow::Participant(id)) => ("participant", Some(id)),
        _ => ("off", None),
    };
    json!({
        "applied": false,
        "following": following,
        "participant": participant,
    })
}

const FOCUS_PARAMS: &[ParamSchema] = &[
    ParamSchema {
        name: "entity",
        kind: "integer",
        required: false,
        description: "Entity id to mark. The entity must be in the level.",
    },
    ParamSchema {
        name: "position",
        kind: "array",
        required: false,
        description: "World position [x, y, z] when no entity is given. Three finite numbers.",
    },
    ParamSchema {
        name: "radius",
        kind: "number",
        required: false,
        description: "Marker radius in metres, 0 to 1e6. Default 0.5. Follow frames this radius.",
    },
    ParamSchema {
        name: "note",
        kind: "string",
        required: false,
        description: "Short note drawn with the marker, at most 128 bytes, no control characters.",
    },
];

const HIGHLIGHT_PARAMS: &[ParamSchema] = &[
    ParamSchema {
        name: "session",
        kind: "integer",
        required: false,
        description: "Hosted session id. Omit for the open external turn (session 0) or the tracked hosted session.",
    },
    ParamSchema {
        name: "scope",
        kind: "string",
        required: true,
        description: "turn (current turn only), session (current turn plus fainter earlier turns) or off.",
    },
];

const FOLLOW_PARAMS: &[ParamSchema] = &[
    ParamSchema {
        name: "participant",
        kind: "integer",
        required: false,
        description: "Accepted remote participant id. Copies that camera until the user moves, Esc, or stop.",
    },
    ParamSchema {
        name: "agent",
        kind: "boolean",
        required: false,
        description: "Frame the agent focus marker until the user moves the camera, Esc, or stop.",
    },
    ParamSchema {
        name: "stop",
        kind: "boolean",
        required: false,
        description: "Stop following. Pass exactly one of participant, agent or stop.",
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

/// `editor.agent_focus`, `editor.agent_changes_highlight` and `editor.collab_follow`.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            schema(
                "editor.agent_focus",
                "agent_focus",
                "Place the agent focus marker on an entity or a world position. View state only; it is not sent to collaborators. The marker fades 30 seconds after the last call.",
                FOCUS_PARAMS,
                "{ applied: false, name, entity, position, radius, note, visible }",
                Permission::Read,
            ),
            agent_focus,
        ),
        (
            schema(
                "editor.agent_changes_highlight",
                "agent_changes_highlight",
                "Choose the agent-changes outline: the current turn, the whole session, or off. The outline entity set is the same ids agent.changes reports for that turn.",
                HIGHLIGHT_PARAMS,
                "{ applied: false, scope, session, turn, entities, earlier }",
                Permission::Read,
            ),
            highlight,
        ),
        (
            schema(
                "editor.collab_follow",
                "collab_follow",
                "Keep the active viewport on an accepted collaborator's camera, or frame the agent focus, until the user moves the camera, presses Esc, or passes stop. Writes the camera and returns applied false.",
                FOLLOW_PARAMS,
                "{ applied: false, following, participant }",
                Permission::EditScene,
            ),
            collab_follow,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_agent::protocol::{Request, Response};
    use regia_app::prelude::*;
    use serde_json::json;

    #[test]
    fn marker_fades_on_a_supplied_clock() {
        assert!(marker_visible(1_000, 1_000));
        assert!(marker_visible(1_000, 1_000 + FOCUS_HOLD_MS - 1));
        assert!(!marker_visible(1_000, 1_000 + FOCUS_HOLD_MS));
        assert!(marker_visible(u64::MAX - 10, u64::MAX));
    }

    #[test]
    fn focus_rejects_a_missing_target_and_follow_rejects_an_unknown_participant() {
        let mut world = World::new();
        let error = agent_focus(&mut world, &json!({})).expect_err("no target");
        assert_eq!(
            error
                .data
                .as_ref()
                .and_then(|data| data.get("code"))
                .and_then(Value::as_str),
            Some("focus_bad_target")
        );
        let error = collab_follow(&mut world, &json!({"participant": 4})).expect_err("no participant");
        assert_eq!(
            error
                .data
                .as_ref()
                .and_then(|data| data.get("code"))
                .and_then(Value::as_str),
            Some("follow_unknown_participant")
        );
    }

    #[test]
    fn follow_frames_the_focus_and_a_camera_change_stops_it() {
        let mut world = World::new();
        world.insert_resource(EditorCamera::default());
        agent_focus(&mut world, &json!({"position": [4.0, 2.0, 1.0], "radius": 1.0})).expect("focus");
        let started = collab_follow(&mut world, &json!({"agent": true})).expect("follow");
        assert_eq!(started["following"], "agent");
        assert!((world.resource::<EditorCamera>().target.x - 4.0).abs() < 1.0e-4);
        assert!((world.resource::<EditorCamera>().target.y - 2.0).abs() < 1.0e-4);
        world.resource_mut::<EditorCamera>().yaw += 0.25;
        note_user_camera(&mut world);
        assert_eq!(follow_value(&world)["following"], "off");
        let yaw = world.resource::<EditorCamera>().yaw;
        tick(&mut world);
        assert_eq!(world.resource::<EditorCamera>().yaw, yaw);
    }

    #[test]
    fn escape_stops_follow_and_a_later_clock_hides_the_marker() {
        let mut world = World::new();
        world.insert_resource(EditorCamera::default());
        world
            .get_resource_or_insert_with(AgentPresence::default)
            .now_override = Some(5_000);
        agent_focus(&mut world, &json!({"position": [0.0, 1.0, 0.0], "note": "here"})).expect("focus");
        assert_eq!(focus_value(&world)["visible"], true);
        collab_follow(&mut world, &json!({"agent": true})).expect("follow");
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        // run_ui allocates a font atlas. Clear it before drop; epaint panics if a delta is left.
        ctx.run_ui(input, |ui| {
            assert!(take_escape(ui, &mut world));
        })
        .textures_delta
        .clear();
        assert_eq!(follow_value(&world)["following"], "off");
        world.resource_mut::<AgentPresence>().now_override = Some(5_000 + FOCUS_HOLD_MS);
        assert_eq!(focus_value(&world)["visible"], false);
    }

    struct Harness {
        app: App,
        root: std::path::PathBuf,
    }

    impl Harness {
        fn new() -> Self {
            let root = regia_test_utils::unique_temp_dir("agent-presence");
            std::fs::create_dir_all(&root).expect("project dir");
            let mut app = App::new();
            app.add_plugins(MinimalPlugins);
            app.init_resource::<crate::selection::Selection>();
            app.insert_resource(crate::agent_ext::EditorProject {
                root: Some(root.clone()),
            });
            app.insert_resource(regia_agent::AgentSettings {
                project_dir: Some(root.clone()),
            });
            app.add_plugins(regia_scene::ScenePlugin);
            app.add_plugins(regia_agent::AgentPlugin);
            app.finish_plugins();
            app.update();
            let open = crate::level_io::new_level(app.world_mut());
            app.world_mut().insert_resource(open);
            let mut permissions = regia_agent::AgentPermissions::default();
            permissions.config.permissions.insert("tools".into());
            permissions.config.permissions.insert("edit_scene".into());
            permissions.config.permissions.insert("assets".into());
            permissions.config.permissions.insert("play".into());
            permissions.config.rate_limit_per_second = 10_000;
            app.insert_resource(permissions);
            crate::agent_ext::install(app.world_mut());
            Self { app, root }
        }

        fn call(&mut self, method: &str, params: Value) -> Response {
            let (tx, rx) = crossbeam_channel::bounded(1);
            let (reply, answer) = crossbeam_channel::bounded(1);
            tx.send(regia_agent::server::Inbound {
                request: Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(1)),
                    method: method.into(),
                    params,
                },
                reply,
            })
            .expect("send request");
            self.app.world_mut().insert_resource(regia_agent::AgentInbox(rx));
            self.app.update();
            answer
                .try_recv()
                .unwrap_or_else(|_| panic!("{method} did not answer"))
        }

        fn call_ok(&mut self, method: &str, params: Value) -> Value {
            let response = self.call(method, params);
            assert!(response.error.is_none(), "{method} failed: {:?}", response.error);
            response.result.expect("result")
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn change_entities(records: &Value) -> BTreeSet<u64> {
        let mut found = BTreeSet::new();
        for record in records["records"].as_array().into_iter().flatten() {
            if let Some(id) = record["summary"].get("entity").and_then(Value::as_u64) {
                found.insert(id);
            }
            if let Some(target) = record["target"].as_str()
                && let Some(rest) = target.strip_prefix("entity ")
                && let Some(token) = rest.split_whitespace().next()
                && let Ok(id) = token.parse::<u64>()
            {
                found.insert(id);
            }
        }
        found
    }

    #[test]
    fn agent_focus_places_the_marker_through_the_protocol() {
        let mut harness = Harness::new();
        let spawned = harness.call_ok("scene.spawn", json!({"name": "Crate"}));
        let entity = spawned["entity"].as_u64().expect("spawned entity");
        let on_entity = harness.call_ok(
            "editor.agent_focus",
            json!({"entity": entity, "note": "this one"}),
        );
        assert_eq!(on_entity["entity"].as_u64(), Some(entity));
        assert_eq!(on_entity["position"], Value::Null);
        assert_eq!(on_entity["note"], "this one");
        assert_eq!(on_entity["visible"], true);
        assert_eq!(on_entity["applied"], false);

        let on_point = harness.call_ok(
            "editor.agent_focus",
            json!({"position": [4.0, 2.0, 1.0], "radius": 3.0}),
        );
        assert_eq!(on_point["entity"], Value::Null);
        assert_eq!(on_point["position"], json!([4.0, 2.0, 1.0]));
        assert_eq!(on_point["radius"].as_f64(), Some(3.0));

        // A refused call names its reason and leaves the last marker in place.
        let error = harness
            .call("editor.agent_focus", json!({"radius": 1.0}))
            .error
            .expect("a call without a target is refused");
        assert_eq!(
            error
                .data
                .as_ref()
                .and_then(|data| data.get("code"))
                .and_then(Value::as_str),
            Some("focus_bad_target")
        );
        assert_eq!(
            focus_value(harness.app.world())["position"],
            json!([4.0, 2.0, 1.0])
        );
    }

    #[test]
    fn outline_matches_agent_changes_for_a_scripted_turn() {
        let mut harness = Harness::new();
        harness.call_ok("editor.agent_turn", json!({"action": "begin", "label": "first"}));
        let first = harness.call_ok("scene.spawn", json!({"name": "Crate"}));
        let first_id = first["entity"].as_u64().expect("first entity");
        harness.call_ok("editor.agent_turn", json!({"action": "end"}));
        harness.call_ok("editor.agent_turn", json!({"action": "begin", "label": "second"}));
        let second = harness.call_ok("scene.spawn", json!({"name": "Lamp"}));
        let second_id = second["entity"].as_u64().expect("second entity");
        let changes = harness.call_ok("agent.changes", json!({}));
        let all = change_entities(&changes);
        assert!(all.contains(&first_id) && all.contains(&second_id), "{changes}");
        let turn = harness.call_ok("editor.agent_changes_highlight", json!({"scope": "turn"}));
        let turn_ids: BTreeSet<u64> = turn["entities"]
            .as_array()
            .expect("turn entities")
            .iter()
            .filter_map(Value::as_u64)
            .collect();
        assert_eq!(turn_ids, BTreeSet::from([second_id]));
        let session = harness.call_ok("editor.agent_changes_highlight", json!({"scope": "session"}));
        let session_entities = session["entities"].as_array().expect("session entities");
        let session_earlier = session["earlier"].as_array().expect("session earlier");
        let session_ids: BTreeSet<u64> = session_entities
            .iter()
            .chain(session_earlier)
            .filter_map(Value::as_u64)
            .collect();
        assert_eq!(session_ids, BTreeSet::from([first_id, second_id]));
        let earlier: BTreeSet<u64> = session_earlier.iter().filter_map(Value::as_u64).collect();
        assert_eq!(earlier, BTreeSet::from([first_id]));
        let off = harness.call_ok("editor.agent_changes_highlight", json!({"scope": "off"}));
        assert!(off["entities"].as_array().expect("off entities").is_empty());
        let world = harness.app.world();
        assert!(regia_agent::seeing_overlays::segments_for(world, &["agent_changes"]).is_empty());
        harness.call_ok("editor.agent_changes_highlight", json!({"scope": "turn"}));
        let world = harness.app.world();
        let outlined = world.resource::<regia_agent::AgentChangeOutline>();
        assert_eq!(outlined.turn, vec![second_id]);
        assert!(outlined.enabled);
    }

    #[test]
    fn a_dispatched_focus_marks_an_entity_or_a_position_and_refuses_no_target() {
        let mut harness = Harness::new();
        let crate_id = harness.call_ok("scene.spawn", json!({"name": "Crate"}))["entity"]
            .as_u64()
            .expect("entity");
        let on_entity = harness.call_ok(
            "editor.agent_focus",
            json!({"entity": crate_id, "note": "this one"}),
        );
        assert_eq!(on_entity["entity"], json!(crate_id));
        assert_eq!(on_entity["position"], Value::Null);
        assert_eq!(on_entity["note"], "this one");
        let at_point = harness.call_ok(
            "editor.agent_focus",
            json!({"position": [4.0, 2.0, 1.0], "radius": 1.0}),
        );
        assert_eq!(at_point["entity"], Value::Null);
        assert_eq!(at_point["position"], json!([4.0, 2.0, 1.0]));
        assert_eq!(focus_value(harness.app.world())["visible"], true);
        let refused = harness
            .call("editor.agent_focus", json!({}))
            .error
            .expect("no target is refused");
        assert_eq!(
            refused.data.as_ref().and_then(|data| data["code"].as_str()),
            Some("focus_bad_target")
        );
        // A refused call leaves the last focus in place.
        assert_eq!(
            focus_value(harness.app.world())["position"],
            json!([4.0, 2.0, 1.0])
        );
    }

    /// The label texts the viewport draws for the agent's focus, seen from in front of it.
    fn drawn_labels(world: &World) -> Vec<String> {
        let view = crate::views::ViewCamera {
            eye: Vec3::new(0.0, 0.0, 10.0),
            target: Vec3::ZERO,
            fov_y: 1.0,
            near: 0.1,
            far: 100.0,
            ortho: false,
        };
        let mut shapes = Vec::new();
        append_viewport_shapes(
            world,
            &view,
            regia_core::math::Vec2::new(800.0, 600.0),
            &mut shapes,
        );
        shapes
            .into_iter()
            .filter_map(|shape| match shape {
                crate::overlays::OverlayShape::Text { text, .. } => Some(text),
                _ => None,
            })
            .collect()
    }

    /// The viewport shows the note of the last accepted focus until it fades, and no refused call
    /// moves it.
    #[test]
    fn a_dispatched_focus_is_drawn_until_it_fades_and_bad_values_do_not_move_it() {
        let mut harness = Harness::new();
        harness
            .app
            .world_mut()
            .get_resource_or_insert_with(AgentPresence::default)
            .now_override = Some(5_000);
        assert!(drawn_labels(harness.app.world()).is_empty(), "no focus yet");
        let placed = harness.call_ok(
            "editor.agent_focus",
            json!({"position": [0.0, 0.0, 0.0], "radius": 2.0, "note": "look here"}),
        );
        assert_eq!(placed["radius"], 2.0);
        assert_eq!(placed["visible"], true);
        for bad in [
            json!({"entity": u64::MAX}),
            json!({"entity": "crate"}),
            json!({"position": [1.0, 2.0]}),
            json!({"position": [1.0, 2.0, "3"]}),
            json!({"position": [1.0, 2.0, 3.0], "radius": -1.0}),
            json!({"position": [1.0, 2.0, 3.0], "note": "n".repeat(MAX_NOTE_BYTES + 1)}),
            json!({"position": [1.0, 2.0, 3.0], "note": "two\nlines"}),
        ] {
            let refused = harness
                .call("editor.agent_focus", bad.clone())
                .error
                .unwrap_or_else(|| panic!("{bad} is refused"));
            let data = refused.data.expect("data");
            assert_eq!(data["code"], "focus_bad_target", "{bad}");
            assert_eq!(data["error_code"], "focus_bad_target", "{bad}");
        }
        let unlisted = harness
            .call(
                "editor.agent_focus",
                json!({"position": [1.0, 2.0, 3.0], "colour": "red"}),
            )
            .error
            .expect("an unlisted key is refused");
        assert_eq!(unlisted.data.expect("data")["param"], "colour");

        let labels = drawn_labels(harness.app.world());
        assert_eq!(labels.len(), 1, "{labels:?}");
        assert!(labels[0].ends_with("look here"), "{labels:?}");
        harness
            .app
            .world_mut()
            .resource_mut::<AgentPresence>()
            .now_override = Some(5_000 + FOCUS_HOLD_MS);
        assert!(drawn_labels(harness.app.world()).is_empty(), "faded");
    }
}
