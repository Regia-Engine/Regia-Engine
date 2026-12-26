// SPDX-License-Identifier: MPL-2.0
//! The keyboard focus ring (`book/agents/editor-a11y.md` § Keyboard focus ring).
//!
//! Every focusable widget of the editor (buttons, checkboxes, text fields, dock tabs, menu
//! entries, sliders) gets a 2 px ring in the look's focus color ([`theme::focus_ring_color`])
//! while it holds focus and that focus came from the keyboard: Tab or Shift+Tab, the arrow keys
//! that move focus, or a screen reader's focus request. A pointer press or touch hides the ring,
//! so a text field clicked into shows only its caret; the next Tab shows it again.
//!
//! egui keeps the focused widget but not how focus got there. [`paint`] runs once at the end of
//! each shell pass: it reads the pass's input events, keeps the last input kind in the context's
//! temporary data, decides visibility when focus changes (keyboard last: visible; pointer last:
//! hidden) and strokes the ring outside the focused widget's interaction rectangle on that
//! widget's own layer, so it is drawn above the widget and below any window over it. The
//! snapshot it returns is published as the [`FocusRing`] resource and read by
//! `editor.focus_ring`.

use egui::{Color32, Event, Id, Key, Rect};
use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::theme;

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

/// How focus last moved, as far as the ring is concerned.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FocusInput {
    /// Tab, a focus-moving arrow key or a screen reader's focus request (the state before any
    /// input, so focus a panel gives on opening shows its ring).
    #[default]
    Keyboard,
    /// A pointer button press or a touch.
    Pointer,
}

impl FocusInput {
    /// The protocol name: `"keyboard"` or `"pointer"`.
    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            Self::Keyboard => "keyboard",
            Self::Pointer => "pointer",
        }
    }
}

/// The focused widget as the ring sees it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FocusedWidget {
    /// egui's widget id (`Id::value`).
    pub id: u64,
    /// The widget's interaction rectangle, points.
    pub rect: Rect,
    /// Whether the widget is a text field (it keeps a caret; arrow keys move the caret, not focus).
    pub text_field: bool,
}

/// The ring drawn this pass.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RingShape {
    /// The rectangle the ring is stroked outside of, points.
    pub rect: Rect,
    /// The look's focus color.
    pub color: Color32,
    /// Stroke width, points ([`crate::theme::FOCUS_RING_WIDTH`]).
    pub width: f32,
}

/// The focus ring after the last shell pass (read by `editor.focus_ring`).
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq)]
pub struct FocusRing {
    /// Whether the ring is shown for the focused widget.
    pub visible: bool,
    /// How focus last moved.
    pub last_input: FocusInput,
    /// The focused widget, if any widget has focus and was laid out.
    pub focused: Option<FocusedWidget>,
    /// The ring drawn, when `visible` and a widget is focused.
    pub ring: Option<RingShape>,
}

/// Kept between passes in the context's temporary data.
#[derive(Clone, Copy, Debug, Default)]
struct State {
    last_input: FocusInput,
    focused: Option<Id>,
    visible: bool,
}

fn state_id() -> Id {
    Id::new("regia_editor::focus_visible")
}

/// The input kind `event` reports for the ring, if any. Arrow keys count only outside a text
/// field (inside one they move the caret).
fn input_of(event: &Event, in_text_field: bool) -> Option<FocusInput> {
    match event {
        Event::Key {
            key, pressed: true, ..
        } => match key {
            Key::Tab => Some(FocusInput::Keyboard),
            Key::ArrowUp | Key::ArrowDown | Key::ArrowLeft | Key::ArrowRight if !in_text_field => {
                Some(FocusInput::Keyboard)
            }
            _ => None,
        },
        Event::PointerButton { pressed: true, .. } => Some(FocusInput::Pointer),
        Event::Touch {
            phase: egui::TouchPhase::Start,
            ..
        } => Some(FocusInput::Pointer),
        Event::AccessKitActionRequest(request) if request.action == egui::accesskit::Action::Focus => {
            Some(FocusInput::Keyboard)
        }
        _ => None,
    }
}

/// Updates the ring state from this pass's input and focus, strokes the ring when it shows, and
/// returns the snapshot. Call once per pass after every panel, window and modal is drawn.
pub fn paint(ctx: &egui::Context) -> FocusRing {
    let _span = tracing::trace_span!(target: "regia_editor", "focus_ring").entered();
    let focused = ctx.memory(|m| m.focused());
    let text_field = focused.is_some_and(|id| egui::text_edit::TextEditState::load(ctx, id).is_some());
    let mut state = ctx.data(|d| d.get_temp::<State>(state_id())).unwrap_or_default();
    let moved_by = ctx.input(|i| i.events.iter().rev().find_map(|e| input_of(e, text_field)));
    match moved_by {
        // egui moves Tab focus at the end of this pass; the ring follows to the new widget next
        // pass through the focus-change branch below.
        Some(input) => {
            state.last_input = input;
            state.visible = input == FocusInput::Keyboard;
        }
        None if focused != state.focused => {
            state.visible = state.last_input == FocusInput::Keyboard;
        }
        None => {}
    }
    state.focused = focused;
    ctx.data_mut(|d| d.insert_temp(state_id(), state));

    let widget = focused.and_then(|id| {
        let response = ctx.read_response(id)?;
        let rect = response.interact_rect;
        rect.is_positive().then_some((id, rect, response.layer_id))
    });
    let mut snapshot = FocusRing {
        visible: state.visible,
        last_input: state.last_input,
        focused: widget.map(|(id, rect, _)| FocusedWidget {
            id: id.value(),
            rect,
            text_field,
        }),
        ring: None,
    };
    if let Some((_, rect, layer)) = widget
        && state.visible
    {
        let tokens = theme::ui_tokens(ctx);
        let color = theme::focus_ring_color(&tokens);
        let radius = tokens.metrics.control_radius;
        let width = tokens.metrics.focus_ring_width;
        ctx.layer_painter(layer).rect_stroke(
            rect,
            egui::CornerRadius::same(radius),
            egui::Stroke::new(width, color),
            egui::StrokeKind::Outside,
        );
        snapshot.ring = Some(RingShape { rect, color, width });
    }
    snapshot
}

/// Stores `ring` as the [`FocusRing`] resource when it differs from the stored one.
pub fn publish(world: &mut World, ring: FocusRing) {
    if world.get_resource::<FocusRing>() != Some(&ring) {
        world.insert_resource(ring);
    }
}

fn rect_json(rect: Rect) -> Value {
    json!([rect.min.x, rect.min.y, rect.max.x, rect.max.y])
}

fn hex(c: Color32) -> String {
    format!("#{:02x}{:02x}{:02x}{:02x}", c.r(), c.g(), c.b(), c.a())
}

/// The snapshot as the protocol answers it.
#[must_use]
pub fn to_json(ring: &FocusRing) -> Value {
    json!({
        "visible": ring.visible,
        "last_input": ring.last_input.key(),
        "focused": ring.focused.map(|f| json!({
            "id": f.id,
            "rect": rect_json(f.rect),
            "text_field": f.text_field,
        })),
        "ring": ring.ring.map(|r| json!({
            "rect": rect_json(r.rect),
            "color": hex(r.color),
            "width": r.width,
        })),
    })
}

fn editor_focus_ring(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let ring = world.get_resource::<FocusRing>().copied().unwrap_or_default();
    Ok(to_json(&ring))
}

/// The focus ring method.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.focus_ring",
            tool: "focus_ring",
            description: "The keyboard focus ring after the last editor frame: whether it shows, how focus last moved (keyboard: Tab, focus-moving arrows or a screen reader's focus request; pointer: a press or touch), the focused widget (egui id, interaction rect [x0, y0, x1, y1] in points, text_field) and the ring drawn (rect, color #rrggbbaa, width 2). The ring shows only for keyboard focus, in every look.",
            params: &[],
            result: "{ visible, last_input, focused: { id, rect, text_field } | null, ring: { rect, color, width } | null }",
            mutating: false,
            permission: Permission::Read,
        },
        editor_focus_ring as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(key: Key) -> Event {
        Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    #[test]
    fn input_kinds() {
        assert_eq!(input_of(&key(Key::Tab), true), Some(FocusInput::Keyboard));
        assert_eq!(input_of(&key(Key::ArrowDown), false), Some(FocusInput::Keyboard));
        assert_eq!(input_of(&key(Key::ArrowDown), true), None);
        assert_eq!(input_of(&key(Key::Enter), false), None);
        assert_eq!(
            input_of(
                &Event::PointerButton {
                    pos: egui::Pos2::ZERO,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                false
            ),
            Some(FocusInput::Pointer)
        );
        assert_eq!(
            input_of(
                &Event::PointerButton {
                    pos: egui::Pos2::ZERO,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
                false
            ),
            None
        );
    }

    /// A text field focused by a program (no input yet) shows the ring; a press hides it and
    /// a Tab to the next widget brings it back; the snapshot names the widget and the ring.
    #[test]
    fn the_ring_follows_the_last_input() {
        let ctx = egui::Context::default();
        let id = Id::new("focus-visible-field");
        let mut text = String::from("abc");
        let mut run = |events: Vec<Event>, focus: bool| {
            let mut ring = FocusRing::default();
            let raw = egui::RawInput {
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                let response = ui.add(crate::controls::floor_singleline(ui, &mut text).id(id));
                if focus {
                    response.request_focus();
                }
                // Tab needs a second focusable widget to move to.
                let _next = ui.button("Next");
                ring = paint(ui.ctx());
            });
            out.textures_delta.clear();
            ring
        };
        run(Vec::new(), true);
        let shown = run(Vec::new(), false);
        assert!(shown.visible);
        assert_eq!(shown.focused.map(|f| f.text_field), Some(true));
        let ring = shown.ring.unwrap_or_else(|| panic!("no ring: {shown:?}"));
        assert_eq!(ring.width, crate::theme::FOCUS_RING_WIDTH);
        assert_eq!(Some(ring.rect), shown.focused.map(|f| f.rect));
        let pressed = run(
            vec![Event::PointerButton {
                pos: egui::pos2(-50.0, -50.0),
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
            true,
        );
        assert!(!pressed.visible);
        assert_eq!(pressed.last_input, FocusInput::Pointer);
        assert!(pressed.ring.is_none());
        // egui moves Tab focus at the end of the pass; the button draws focused on the next one.
        run(vec![key(Key::Tab)], false);
        let tabbed = run(Vec::new(), false);
        assert!(tabbed.visible);
        assert_eq!(tabbed.last_input, FocusInput::Keyboard);
        assert_eq!(tabbed.focused.map(|f| f.text_field), Some(false));
        assert!(tabbed.ring.is_some(), "no ring after Tab: {tabbed:?}");
        let json = to_json(&tabbed);
        assert_eq!(json["last_input"], "keyboard");
        assert_eq!(json["ring"]["width"], 2.0);
    }
}
