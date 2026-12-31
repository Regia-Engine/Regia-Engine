// SPDX-License-Identifier: MPL-2.0
//! The modal dialog stack (ADR-16010): every open dialog window registers here each frame, in
//! the order it first appeared, and the newest one is the top.
//!
//! - **Keys go to the top only.** While any dialog is open, Enter and Escape are taken out of
//!   the frame's input before the editor reads it, and handed back only while the top dialog
//!   draws; whatever it leaves unused is dropped, so a key press never answers two dialogs or
//!   also fires an editor shortcut.
//! - **One veil.** The top dialog draws on [`egui::Order::Foreground`] directly above the veil,
//!   a window-sized area that dims what is behind it and takes every click and drag, so clicks
//!   under it reach nothing; the top dialog is also egui's modal layer, which keeps keyboard
//!   focus out of the layers behind. Lower dialogs and the toast stack draw on
//!   [`egui::Order::Middle`], under the veil, so a toast never paints over a dialog.
//! - **Escape releases a text field first.** When the top dialog's text field held the keyboard
//!   focus, the Escape that releases it does not also close the dialog.
//! - **Focus stays in the top dialog.** A widget focused in a lower dialog or in the editor
//!   behind the veil loses the focus, so Enter reaches the top dialog's own default. A popup over
//!   the top dialog (a color picker, a drop-down's field) counts as part of it.

use regia_ecs::prelude::*;
use serde_json::{Value, json};

/// One open dialog.
#[derive(Debug, Clone)]
struct Entry {
    /// The caller's stable key (`save_all`, an extension dialog id).
    key: String,
    /// The window title.
    title: String,
    /// The window's area id, once it has drawn.
    area: Option<egui::Id>,
    /// The frame it last drew in.
    seen: u64,
}

/// The open dialogs, bottom to top (an edit-world resource).
#[derive(Resource, Debug, Default)]
pub struct DialogStack {
    entries: Vec<Entry>,
    /// The key of this frame's top dialog (decided when the frame starts).
    top: Option<String>,
    /// Enter and Escape events taken out of this frame's input.
    held: Vec<egui::Event>,
    /// The frame the start-of-frame pass ran for.
    frame: Option<u64>,
    /// The top dialog's text field held the focus when the last frame ended.
    text_focus_in_top: bool,
    /// This frame's Escape only releases the top dialog's text field.
    release_only: bool,
}

/// What a dialog may do with this frame's keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DialogKeys {
    /// The dialog is the top of the stack: it gets Enter and Escape and draws above the veil.
    pub top: bool,
}

impl DialogKeys {
    /// The window order the dialog draws on: the top above the veil, the rest under it.
    #[must_use]
    pub fn order(self) -> egui::Order {
        if self.top {
            egui::Order::Foreground
        } else {
            egui::Order::Middle
        }
    }

    /// Takes one unmodified Escape press when this is the top dialog.
    #[must_use]
    pub fn escape(self, ctx: &egui::Context) -> bool {
        self.top && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
    }

    /// Takes one unmodified Enter press when this is the top dialog.
    #[must_use]
    pub fn enter(self, ctx: &egui::Context) -> bool {
        self.top && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter))
    }
}

/// An Enter or Escape key event (press or release, any modifiers).
fn dialog_key(event: &egui::Event) -> bool {
    matches!(
        event,
        egui::Event::Key {
            key: egui::Key::Enter | egui::Key::Escape,
            ..
        }
    )
}

fn escape_press(event: &egui::Event) -> bool {
    matches!(
        event,
        egui::Event::Key {
            key: egui::Key::Escape,
            pressed: true,
            ..
        }
    )
}

/// The dim the veil paints over the window behind the top dialog.
const VEIL: egui::Color32 = egui::Color32::from_black_alpha(96);
/// The veil's area id.
const VEIL_AREA: &str = "regia_editor::dialog_veil";

/// Whether `layer` is the top dialog's window (its area is `area`) or a layer drawn over it: the
/// dialog's own popups. With the window not in the layer order yet, nothing is over it.
fn in_top_dialog(ctx: &egui::Context, layer: egui::LayerId, area: egui::Id) -> bool {
    if layer.id == area {
        return true;
    }
    let top = egui::LayerId::new(egui::Order::Foreground, area);
    ctx.memory(|memory| {
        memory
            .layer_ids()
            .skip_while(|other| *other != top)
            .any(|other| other == layer)
    })
}

impl DialogStack {
    /// Drops the dialogs that did not draw last frame and decides this frame's top. Runs once a
    /// frame, from [`begin_frame`] or from the first dialog that draws.
    fn roll(&mut self, frame: u64) {
        if self.frame == Some(frame) {
            return;
        }
        self.frame = Some(frame);
        self.entries.retain(|entry| entry.seen + 1 >= frame);
        self.top = self.entries.last().map(|entry| entry.key.clone());
        self.held.clear();
        self.release_only = false;
    }

    /// The window area of the top dialog.
    fn top_area(&self) -> Option<egui::Id> {
        self.entries.last().and_then(|entry| entry.area)
    }

    /// Whether any dialog is open.
    #[must_use]
    pub fn any_open(&self) -> bool {
        !self.entries.is_empty()
    }

    /// The open dialogs, bottom to top: (key, title).
    pub fn open(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries
            .iter()
            .map(|entry| (entry.key.as_str(), entry.title.as_str()))
    }

    /// The top dialog's key.
    #[must_use]
    pub fn top(&self) -> Option<&str> {
        self.entries.last().map(|entry| entry.key.as_str())
    }
}

/// Whether a dialog was open when the last frame ended (the toast stack draws under the veil).
#[must_use]
pub fn any_open(world: &World) -> bool {
    world
        .get_resource::<DialogStack>()
        .is_some_and(DialogStack::any_open)
}

/// Start of the editor frame, before anything reads keys: with a dialog open, takes Enter and
/// Escape out of the input (the top dialog gets them back) and drops a keyboard focus held
/// outside the top dialog.
pub fn begin_frame(ctx: &egui::Context, world: &mut World) {
    let Some(mut stack) = world.get_resource_mut::<DialogStack>() else {
        return;
    };
    if stack.entries.is_empty() && stack.frame.is_some() {
        stack.text_focus_in_top = false;
        return;
    }
    let frame = ctx.cumulative_frame_nr();
    stack.roll(frame);
    if stack.entries.is_empty() {
        stack.text_focus_in_top = false;
        return;
    }
    let _span = tracing::info_span!("dialog_stack_begin").entered();
    let held = ctx.input_mut(|i| {
        let mut held = Vec::new();
        i.events.retain(|event| {
            if dialog_key(event) {
                held.push(event.clone());
                false
            } else {
                true
            }
        });
        held
    });
    // egui itself drops a text field's focus on Escape; this Escape stops there.
    stack.release_only = stack.text_focus_in_top && held.iter().any(escape_press);
    stack.text_focus_in_top = false;
    stack.held = held;
    if let Some(area) = stack.top_area()
        && let Some(focused) = ctx.memory(egui::Memory::focused)
        && ctx
            .read_response(focused)
            .is_some_and(|response| !in_top_dialog(ctx, response.layer_id, area))
    {
        ctx.memory_mut(|memory| memory.surrender_focus(focused));
    }
}

/// Before a dialog's window draws: registers it (a new dialog goes on top next frame) and, for
/// the top dialog, hands back this frame's Enter and Escape. Draw the window on
/// [`DialogKeys::order`], then call [`end`].
pub fn begin(ctx: &egui::Context, world: &mut World, key: &str, title: &str) -> DialogKeys {
    let frame = ctx.cumulative_frame_nr();
    let mut stack = world.get_resource_or_insert_with(DialogStack::default);
    stack.roll(frame);
    match stack.entries.iter_mut().find(|entry| entry.key == key) {
        Some(entry) => {
            entry.seen = frame;
            title.clone_into(&mut entry.title);
        }
        None => stack.entries.push(Entry {
            key: key.to_owned(),
            title: title.to_owned(),
            area: None,
            seen: frame,
        }),
    }
    let top = stack.top.as_deref() == Some(key);
    if top {
        let release_only = stack.release_only;
        let mut held = std::mem::take(&mut stack.held);
        if release_only {
            held.retain(|event| !escape_press(event));
        }
        ctx.input_mut(|i| i.events.extend(held));
    }
    DialogKeys { top }
}

/// After a dialog's window drew: records its layer and drops the keys the top dialog left
/// unused, so they reach nothing behind it.
pub fn end(
    ctx: &egui::Context,
    world: &mut World,
    key: &str,
    keys: DialogKeys,
    layer: Option<egui::LayerId>,
) {
    if let Some(mut stack) = world.get_resource_mut::<DialogStack>()
        && let Some(entry) = stack.entries.iter_mut().find(|entry| entry.key == key)
        && let Some(layer) = layer
    {
        entry.area = Some(layer.id);
    }
    if keys.top {
        ctx.input_mut(|i| i.events.retain(|event| !dialog_key(event)));
    }
}

/// End of the editor's modal pass: closes the dialogs that did not draw, keeps the lower ones
/// above the toasts, draws the veil under the top dialog, makes the top dialog egui's modal
/// layer for the next frame and notes whether its text field holds the focus.
pub fn end_frame(ctx: &egui::Context, world: &mut World) {
    let Some(mut stack) = world.get_resource_mut::<DialogStack>() else {
        return;
    };
    let frame = ctx.cumulative_frame_nr();
    stack.roll(frame);
    stack.held.clear();
    stack.entries.retain(|entry| entry.seen == frame);
    let Some(area) = stack.top_area() else {
        stack.text_focus_in_top = false;
        return;
    };
    let _span = tracing::info_span!("dialog_stack_end").entered();
    let count = stack.entries.len();
    for entry in &stack.entries[..count - 1] {
        if let Some(lower) = entry.area {
            ctx.move_to_top(egui::LayerId::new(egui::Order::Middle, lower));
        }
    }
    let top = egui::LayerId::new(egui::Order::Foreground, area);
    // egui's hit test does not consult the modal layer, so the veil is a widget: a window-sized
    // area that takes every click and drag, with the top dialog kept directly above it.
    let rect = ctx.content_rect();
    let veil = egui::Area::new(egui::Id::new(VEIL_AREA))
        .order(egui::Order::Foreground)
        .fixed_pos(rect.min)
        .constrain(false)
        .show(ctx, |ui| {
            ui.painter().rect_filled(rect, 0.0, VEIL);
            ui.allocate_rect(rect, egui::Sense::CLICK | egui::Sense::DRAG);
        });
    ctx.set_sublayer(veil.response.layer_id, top);
    ctx.memory_mut(|memory| memory.set_modal_layer(top));
    stack.text_focus_in_top = ctx.text_edit_focused()
        && ctx
            .memory(egui::Memory::focused)
            .and_then(|focused| ctx.read_response(focused))
            .is_some_and(|response| in_top_dialog(ctx, response.layer_id, area));
}

/// The stack's part of the `editor.dialogs` answer (`crate::extension::ui_kit` registers the
/// method and lists what each extension dialog asks): `open` bottom to top, `top` and `veil`.
#[must_use]
pub fn agent_state(world: &World) -> [(&'static str, Value); 3] {
    let stack = world.get_resource::<DialogStack>();
    let top = stack.and_then(DialogStack::top);
    let open: Vec<Value> = stack
        .map(|stack| {
            stack
                .open()
                .map(|(key, title)| json!({ "key": key, "title": title, "top": Some(key) == top }))
                .collect()
        })
        .unwrap_or_default();
    [
        ("open", json!(open)),
        ("top", json!(top)),
        ("veil", json!(top.is_some())),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_event(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    /// Runs one frame: the start-of-frame pass, then each named dialog as an empty window, then
    /// the end pass. Returns which dialog took the Escape.
    fn run(
        ctx: &egui::Context,
        world: &mut World,
        dialogs: &[&str],
        events: Vec<egui::Event>,
    ) -> Option<String> {
        let raw = egui::RawInput {
            events,
            ..Default::default()
        };
        let mut took = None;
        let mut out = ctx.run_ui(raw, |ui| {
            let ctx = ui.ctx().clone();
            begin_frame(&ctx, world);
            for name in dialogs {
                let keys = begin(&ctx, world, name, name);
                let shown = egui::Window::new(*name)
                    .id(egui::Id::new(("dialog-stack-test", *name)))
                    .order(keys.order())
                    .show(&ctx, |ui| ui.label(*name));
                if keys.escape(&ctx) {
                    took = Some((*name).to_owned());
                }
                end(
                    &ctx,
                    world,
                    name,
                    keys,
                    shown.map(|inner| inner.response.layer_id),
                );
            }
            end_frame(&ctx, world);
        });
        out.textures_delta.clear();
        took
    }

    #[test]
    fn the_newest_dialog_is_the_top_and_takes_escape_alone() {
        let ctx = egui::Context::default();
        let mut world = World::new();
        world.init_resource::<DialogStack>();
        run(&ctx, &mut world, &["a"], Vec::new());
        run(&ctx, &mut world, &["a", "b"], Vec::new());
        let stack = world.resource::<DialogStack>();
        assert_eq!(stack.top(), Some("b"));
        assert_eq!(stack.open().map(|(key, _)| key).collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(
            run(&ctx, &mut world, &["a", "b"], vec![key_event(egui::Key::Escape)]).as_deref(),
            Some("b")
        );
        // "b" closes: "a" is the top from the next frame.
        run(&ctx, &mut world, &["a"], Vec::new());
        assert_eq!(world.resource::<DialogStack>().top(), Some("a"));
        assert_eq!(
            run(&ctx, &mut world, &["a"], vec![key_event(egui::Key::Escape)]).as_deref(),
            Some("a")
        );
        run(&ctx, &mut world, &[], Vec::new());
        assert!(!any_open(&world));
    }

    #[test]
    fn a_key_left_by_the_top_dialog_reaches_nothing_behind_it() {
        let ctx = egui::Context::default();
        let mut world = World::new();
        world.init_resource::<DialogStack>();
        run(&ctx, &mut world, &["a"], Vec::new());
        let raw = egui::RawInput {
            events: vec![key_event(egui::Key::Enter)],
            ..Default::default()
        };
        let mut seen_after = true;
        let mut out = ctx.run_ui(raw, |ui| {
            let ctx = ui.ctx().clone();
            begin_frame(&ctx, &mut world);
            assert!(
                !ctx.input(|i| i.key_pressed(egui::Key::Enter)),
                "taken at frame start"
            );
            let keys = begin(&ctx, &mut world, "a", "a");
            assert!(
                ctx.input(|i| i.key_pressed(egui::Key::Enter)),
                "handed to the top"
            );
            end(&ctx, &mut world, "a", keys, None);
            seen_after = ctx.input(|i| i.key_pressed(egui::Key::Enter));
            end_frame(&ctx, &mut world);
        });
        out.textures_delta.clear();
        assert!(!seen_after, "the unused Enter is dropped");
    }

    /// One frame with the dialog "form" open; with `popup`, a text field in a popup layer over it.
    /// Returns the text field's id, and whether the dialog took an Escape.
    fn popup_frame(
        ctx: &egui::Context,
        world: &mut World,
        dialog: bool,
        popup: bool,
        events: Vec<egui::Event>,
    ) -> (Option<egui::Id>, bool) {
        let raw = egui::RawInput {
            events,
            ..Default::default()
        };
        let mut field = None;
        let mut took = false;
        let mut out = ctx.run_ui(raw, |ui| {
            let ctx = ui.ctx().clone();
            begin_frame(&ctx, world);
            let show_popup = |field: &mut Option<egui::Id>| {
                egui::Area::new(egui::Id::new("dialog-stack-test-popup"))
                    .order(egui::Order::Foreground)
                    .show(&ctx, |ui| {
                        let mut text = String::new();
                        let line = crate::controls::floor_text_line(ui, &mut text);
                        *field = Some(ui.add(line).id);
                    });
            };
            if popup && !dialog {
                show_popup(&mut field);
            }
            if dialog {
                let keys = begin(&ctx, world, "form", "form");
                let shown = egui::Window::new("form").order(keys.order()).show(&ctx, |ui| {
                    ui.label("form");
                    if popup {
                        show_popup(&mut field);
                    }
                });
                took = keys.escape(&ctx);
                end(
                    &ctx,
                    world,
                    "form",
                    keys,
                    shown.map(|inner| inner.response.layer_id),
                );
            }
            end_frame(&ctx, world);
        });
        out.textures_delta.clear();
        (field, took)
    }

    #[test]
    fn a_text_field_in_the_top_dialogs_popup_keeps_the_focus_and_takes_the_first_escape() {
        let ctx = egui::Context::default();
        let mut world = World::new();
        world.init_resource::<DialogStack>();
        for _ in 0..2 {
            popup_frame(&ctx, &mut world, true, false, Vec::new());
        }
        let (field, _) = popup_frame(&ctx, &mut world, true, true, Vec::new());
        let field = field.expect("the popup's text field");
        ctx.memory_mut(|memory| memory.request_focus(field));
        for _ in 0..3 {
            popup_frame(&ctx, &mut world, true, true, Vec::new());
        }
        assert_eq!(
            ctx.memory(egui::Memory::focused),
            Some(field),
            "a popup over the top dialog keeps the focus"
        );
        let escape = || vec![key_event(egui::Key::Escape)];
        let (_, took) = popup_frame(&ctx, &mut world, true, true, escape());
        assert!(
            !took,
            "the Escape that leaves the field does not close the dialog"
        );
        assert_eq!(ctx.memory(egui::Memory::focused), None);
        let (_, took) = popup_frame(&ctx, &mut world, true, true, escape());
        assert!(took, "the next Escape answers the dialog");
    }

    #[test]
    fn a_popup_open_before_the_dialog_loses_the_focus() {
        let ctx = egui::Context::default();
        let mut world = World::new();
        world.init_resource::<DialogStack>();
        let (field, _) = popup_frame(&ctx, &mut world, false, true, Vec::new());
        ctx.memory_mut(|memory| memory.request_focus(field.expect("the popup's text field")));
        popup_frame(&ctx, &mut world, false, true, Vec::new());
        assert!(ctx.memory(egui::Memory::focused).is_some());
        for _ in 0..3 {
            popup_frame(&ctx, &mut world, true, false, Vec::new());
        }
        assert_eq!(ctx.memory(egui::Memory::focused), None);
    }
}
