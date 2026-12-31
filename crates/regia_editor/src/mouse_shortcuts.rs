// SPDX-License-Identifier: MPL-2.0
//! Mouse buttons as command shortcuts (ADR-16754 (6)).
//!
//! A command may have a mouse shortcut beside its key: the middle, back or forward button with any
//! of Ctrl (Cmd on macOS), Alt and Shift, written like a key chord (`Ctrl+MouseBack`). The left and
//! right buttons have no name here, since they select and open menus. A mouse shortcut has a scope
//! as a key has, and is saved in the `mouse` table of `editor_keymap.ron`
//! ([`crate::editor_keymap`]).
//!
//! Back and forward run their command on the press; middle runs it on a click, so a middle drag
//! still pans a view. The modifiers must match exactly. A press that ran a command is
//! [`claimed`]: the Content Browser, whose folder history uses back and forward, leaves it alone.

use std::collections::BTreeMap;

use crate::command_palette::{BindError, CommandKeymap, HOLD_COMMANDS, find};
use crate::editor_keymap::ShortcutScope;

/// A mouse button that can be a shortcut.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ShortcutButton {
    /// The middle button (the wheel).
    Middle,
    /// The back side button.
    Back,
    /// The forward side button.
    Forward,
}

impl ShortcutButton {
    /// Every button, in the order they are tried.
    pub const ALL: [Self; 3] = [Self::Middle, Self::Back, Self::Forward];

    /// The name in the keymap file and the agent protocol.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Middle => "MouseMiddle",
            Self::Back => "MouseBack",
            Self::Forward => "MouseForward",
        }
    }

    /// The button called `name` (case-insensitive).
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|button| button.name().eq_ignore_ascii_case(name))
    }

    /// egui's button.
    #[must_use]
    pub const fn pointer(self) -> egui::PointerButton {
        match self {
            Self::Middle => egui::PointerButton::Middle,
            Self::Back => egui::PointerButton::Extra1,
            Self::Forward => egui::PointerButton::Extra2,
        }
    }

    /// Whether the button's shortcut fires in this frame.
    fn fires(self, input: &egui::InputState) -> bool {
        match self {
            Self::Middle => input.pointer.button_clicked(self.pointer()),
            Self::Back | Self::Forward => input.pointer.button_pressed(self.pointer()),
        }
    }
}

/// A mouse shortcut: modifiers and one button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MouseChord {
    /// Ctrl (Cmd on macOS).
    pub command: bool,
    /// Shift.
    pub shift: bool,
    /// Alt (Option on macOS).
    pub alt: bool,
    /// The button.
    pub button: ShortcutButton,
}

impl MouseChord {
    /// Parses `Ctrl+Alt+Shift+MouseBack` (any order and case of the modifiers). `None` for another
    /// button, an unknown or repeated modifier, or an empty text.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let (mods, button) = match text.rsplit_once('+') {
            Some((mods, button)) => (Some(mods), button),
            None => (None, text),
        };
        let mut chord = Self {
            command: false,
            shift: false,
            alt: false,
            button: ShortcutButton::parse(button.trim())?,
        };
        for name in mods.into_iter().flat_map(|mods| mods.split('+')).map(str::trim) {
            let is = |other: &str| name.eq_ignore_ascii_case(other);
            let slot = if is("ctrl") || is("cmd") || is("command") {
                &mut chord.command
            } else if is("shift") {
                &mut chord.shift
            } else if is("alt") || is("option") {
                &mut chord.alt
            } else {
                return None;
            };
            if std::mem::replace(slot, true) {
                return None;
            }
        }
        Some(chord)
    }

    /// The spelling [`Self::parse`] reads back.
    #[must_use]
    pub fn label(&self) -> String {
        let mut out = String::new();
        for (on, name) in [
            (self.command, "Ctrl+"),
            (self.alt, "Alt+"),
            (self.shift, "Shift+"),
        ] {
            if on {
                out.push_str(name);
            }
        }
        out.push_str(self.button.name());
        out
    }

    /// The label in the host OS's notation, as menus and the palette draw it.
    #[must_use]
    pub fn drawn(&self) -> String {
        crate::os_input::display_shortcut(&self.label(), crate::os_input::KeyOs::host())
    }

    /// Whether the held modifiers are exactly the chord's.
    fn modifiers_match(&self, held: egui::Modifiers) -> bool {
        held.command == self.command && held.shift == self.shift && held.alt == self.alt
    }
}

/// A user's mouse shortcut and where it applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MouseBinding {
    /// The modifiers and button.
    pub chord: MouseChord,
    /// The panel it applies in (global: everywhere).
    pub scope: ShortcutScope,
}

impl CommandKeymap {
    /// The scope a new mouse shortcut of `id` gets when none is named: the one it has, else its
    /// key's.
    #[must_use]
    pub fn mouse_scope_of(&self, id: &str) -> ShortcutScope {
        if let Some(binding) = self.mouse.get(id) {
            binding.scope
        } else if self.bindings.contains_key(id) {
            self.scope_of(id)
        } else {
            crate::editor_keymap::builtin_scope(id)
        }
    }

    /// Gives `id` the mouse shortcut `chord` in `scope`, taking it off another command that has it
    /// in the same scope. The command's key stays. Returns the command it was taken from, if any.
    ///
    /// # Errors
    ///
    /// [`BindError::UnknownCommand`], or [`BindError::HeldCommand`] for a command whose shortcut is
    /// held, not pressed.
    pub fn bind_mouse(
        &mut self,
        id: &str,
        chord: MouseChord,
        scope: ShortcutScope,
    ) -> Result<Option<&'static str>, BindError> {
        let def = find(id).ok_or(BindError::UnknownCommand)?;
        if HOLD_COMMANDS.contains(&def.id) {
            return Err(BindError::HeldCommand);
        }
        let binding = MouseBinding { chord, scope };
        let previous = self
            .mouse
            .iter()
            .find(|(other, held)| **other != def.id && **held == binding)
            .map(|(other, _)| *other);
        if let Some(other) = previous {
            self.mouse.remove(other);
        }
        self.mouse.insert(def.id, binding);
        Ok(previous)
    }

    /// Removes the mouse shortcut of `id`; whether it had one.
    pub fn unbind_mouse(&mut self, id: &str) -> bool {
        self.mouse.remove(id).is_some()
    }

    /// Removes every user shortcut, keys and mouse buttons, and ends a pending recording. Returns
    /// how many shortcuts there were.
    pub fn clear(&mut self) -> usize {
        let count = self.bindings.len() + self.mouse.len();
        *self = Self::default();
        count
    }
}

/// The command a press of `button` with `held` runs while `active` is the scope: the focused
/// panel's binding first, then a global one (not while typing).
#[must_use]
pub fn resolve(
    keymap: &CommandKeymap,
    active: ShortcutScope,
    button: ShortcutButton,
    held: egui::Modifiers,
) -> Option<&'static str> {
    let in_scope = |scope: ShortcutScope| {
        keymap
            .mouse
            .iter()
            .find(|(_, b)| b.scope == scope && b.chord.button == button && b.chord.modifiers_match(held))
            .map(|(id, _)| *id)
    };
    in_scope(active).or_else(|| {
        (active != ShortcutScope::Text)
            .then(|| in_scope(ShortcutScope::Global))
            .flatten()
    })
}

/// The command a mouse shortcut runs in this frame, if any. Its press is [`claimed`].
pub(crate) fn dispatch(
    ctx: &egui::Context,
    keymap: &CommandKeymap,
    active: ShortcutScope,
) -> Option<&'static str> {
    if keymap.mouse.is_empty() {
        return None;
    }
    let (button, id) = ctx.input(|input| {
        ShortcutButton::ALL
            .into_iter()
            .filter(|button| button.fires(input))
            .find_map(|button| Some((button, resolve(keymap, active, button, input.modifiers)?)))
    })?;
    claim(ctx, button);
    Some(id)
}

/// What a frame of recording a mouse shortcut saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Recorded {
    /// The user chose this button and modifiers.
    Chord(MouseChord),
    /// Escape: remove the mouse shortcut.
    Clear,
    /// Another key, or the left or right button: the recording ends and nothing changes, so a
    /// recording left behind in a closed tab cannot hold the shortcuts back.
    Cancel,
}

/// Takes the button of a mouse shortcut being recorded, or what ends the recording. The middle
/// button counts on its release, so the click that records it does not also run the command.
pub(crate) fn take_recorded(ctx: &egui::Context) -> Option<Recorded> {
    if let Some((key, ..)) = ctx.input_mut(crate::editor_keymap::take_key_press) {
        return Some(if key == egui::Key::Escape {
            Recorded::Clear
        } else {
            Recorded::Cancel
        });
    }
    let other = |input: &egui::InputState| {
        input.pointer.button_pressed(egui::PointerButton::Primary)
            || input.pointer.button_pressed(egui::PointerButton::Secondary)
    };
    if ctx.input(other) {
        return Some(Recorded::Cancel);
    }
    let chord = ctx.input(|input| {
        let button = ShortcutButton::ALL.into_iter().find(|button| match button {
            ShortcutButton::Middle => input.pointer.button_released(button.pointer()),
            ShortcutButton::Back | ShortcutButton::Forward => input.pointer.button_pressed(button.pointer()),
        })?;
        Some(MouseChord {
            command: input.modifiers.command,
            shift: input.modifiers.shift,
            alt: input.modifiers.alt,
            button,
        })
    })?;
    claim(ctx, chord.button);
    Some(Recorded::Chord(chord))
}

fn claim_id() -> egui::Id {
    egui::Id::new("regia_editor::mouse_shortcuts::claimed")
}

/// Marks this frame's press of `button` as used.
fn claim(ctx: &egui::Context, button: ShortcutButton) {
    let frame = ctx.cumulative_frame_nr();
    ctx.data_mut(|data| data.insert_temp(claim_id(), (frame, button)));
}

/// Whether a mouse shortcut used this frame's press of `button`, so a panel with its own use of the
/// button leaves it alone.
#[must_use]
pub fn claimed(ctx: &egui::Context, button: ShortcutButton) -> bool {
    let frame = ctx.cumulative_frame_nr();
    ctx.data(|data| data.get_temp::<(u64, ShortcutButton)>(claim_id())) == Some((frame, button))
}

/// What else a user's mouse shortcut hides: the same global shortcut while its panel has the focus,
/// and the Content Browser's folder history.
pub(crate) fn shadows(
    mouse: &BTreeMap<&'static str, MouseBinding>,
    id: &str,
    binding: &MouseBinding,
) -> Vec<String> {
    let mut out = Vec::new();
    if binding.scope != ShortcutScope::Global {
        out.extend(
            mouse
                .iter()
                .filter(|(other, b)| {
                    **other != id && b.chord == binding.chord && b.scope == ShortcutScope::Global
                })
                .map(|(other, _)| format!("{other} (global) while the {} has focus", binding.scope.label())),
        );
    }
    let chord = binding.chord;
    if matches!(binding.scope, ShortcutScope::Global | ShortcutScope::Content)
        && !(chord.command || chord.shift || chord.alt)
    {
        match chord.button {
            ShortcutButton::Back => out.push("the Content Browser's previous folder".to_owned()),
            ShortcutButton::Forward => out.push("the Content Browser's next folder".to_owned()),
            ShortcutButton::Middle => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Modifiers, PointerButton};

    fn chord(text: &str) -> MouseChord {
        MouseChord::parse(text).expect("a mouse shortcut")
    }

    /// One frame with `events`; what a dispatch of `keymap` in the global scope runs.
    fn frame(
        ctx: &egui::Context,
        keymap: &CommandKeymap,
        modifiers: Modifiers,
        mut events: Vec<egui::Event>,
    ) -> Option<&'static str> {
        let mut hit = None;
        events.insert(0, egui::Event::ModifiersChanged(modifiers));
        let input = egui::RawInput {
            events,
            ..Default::default()
        };
        ctx.run_ui(input, |ui| {
            hit = hit.or(dispatch(ui.ctx(), keymap, ShortcutScope::Global));
        })
        .textures_delta
        .clear();
        hit
    }

    fn button(button: PointerButton, pressed: bool, x: f32, modifiers: Modifiers) -> egui::Event {
        egui::Event::PointerButton {
            pos: egui::pos2(x, 10.0),
            button,
            pressed,
            modifiers,
        }
    }

    #[test]
    fn text_parses_and_writes_back_and_other_buttons_are_refused() {
        for text in ["MouseMiddle", "Ctrl+MouseBack", "Ctrl+Alt+Shift+MouseForward"] {
            assert_eq!(chord(text).label(), text);
        }
        assert_eq!(chord("shift+cmd+mouseback").label(), "Ctrl+Shift+MouseBack");
        for text in [
            "",
            "MouseLeft",
            "MouseRight",
            "Ctrl+",
            "Ctrl+Ctrl+MouseBack",
            "Hyper+MouseBack",
            "K",
        ] {
            assert_eq!(MouseChord::parse(text), None, "{text:?}");
        }
    }

    #[test]
    fn binding_moves_the_button_keeps_the_key_and_refuses_held_commands() {
        let mut keymap = CommandKeymap::default();
        let key = crate::command_palette::KeyChord::parse("Ctrl+G").expect("a chord");
        keymap.bind("view.toggle_grid", key).expect("binds");
        let global = ShortcutScope::Global;
        assert_eq!(
            keymap.bind_mouse("view.toggle_grid", chord("MouseBack"), global),
            Ok(None)
        );
        assert_eq!(keymap.bindings["view.toggle_grid"], key);
        assert_eq!(
            keymap.bind_mouse("view.toggle_labels", chord("MouseBack"), global),
            Ok(Some("view.toggle_grid"))
        );
        assert!(!keymap.mouse.contains_key("view.toggle_grid"));
        // Another scope keeps its own.
        assert_eq!(
            keymap.bind_mouse("view.toggle_grid", chord("MouseBack"), ShortcutScope::Outliner),
            Ok(None)
        );
        assert_eq!(keymap.mouse.len(), 2);
        assert_eq!(
            keymap.bind_mouse("camera.fly_forward", chord("MouseBack"), global),
            Err(BindError::HeldCommand)
        );
        assert_eq!(
            keymap.bind_mouse("no.command", chord("MouseBack"), global),
            Err(BindError::UnknownCommand)
        );
        assert_eq!(keymap.clear(), 3);
        assert_eq!(keymap, CommandKeymap::default());
    }

    #[test]
    fn the_focused_scope_wins_modifiers_are_exact_and_typing_keeps_globals_off() {
        let mut keymap = CommandKeymap::default();
        let global = ShortcutScope::Global;
        keymap
            .bind_mouse("view.toggle_grid", chord("MouseBack"), global)
            .expect("binds");
        keymap
            .bind_mouse("view.toggle_labels", chord("MouseBack"), ShortcutScope::Outliner)
            .expect("binds");
        let run = |scope, held| resolve(&keymap, scope, ShortcutButton::Back, held);
        assert_eq!(
            run(ShortcutScope::Outliner, Modifiers::NONE),
            Some("view.toggle_labels")
        );
        assert_eq!(
            run(ShortcutScope::Viewport, Modifiers::NONE),
            Some("view.toggle_grid")
        );
        assert_eq!(run(ShortcutScope::Viewport, Modifiers::SHIFT), None);
        assert_eq!(run(ShortcutScope::Text, Modifiers::NONE), None);
    }

    #[test]
    fn side_buttons_fire_once_on_the_press_and_middle_on_a_click_only() {
        let mut keymap = CommandKeymap::default();
        let global = ShortcutScope::Global;
        keymap
            .bind_mouse("view.toggle_grid", chord("Alt+MouseBack"), global)
            .expect("binds");
        keymap
            .bind_mouse("view.toggle_labels", chord("MouseMiddle"), global)
            .expect("binds");
        let ctx = egui::Context::default();
        let (none, alt) = (Modifiers::NONE, Modifiers::ALT);
        assert_eq!(frame(&ctx, &keymap, none, vec![]), None);
        let press = vec![button(PointerButton::Extra1, true, 10.0, alt)];
        assert_eq!(frame(&ctx, &keymap, alt, press), Some("view.toggle_grid"));
        let release = vec![button(PointerButton::Extra1, false, 10.0, alt)];
        assert_eq!(frame(&ctx, &keymap, alt, release), None);
        // A click of the middle button runs it, a drag does not.
        for (to, ran) in [(10.0, Some("view.toggle_labels")), (300.0, None)] {
            let press = vec![button(PointerButton::Middle, true, 10.0, none)];
            assert_eq!(frame(&ctx, &keymap, none, press), None);
            let moved = vec![egui::Event::PointerMoved(egui::pos2(to, 10.0))];
            assert_eq!(frame(&ctx, &keymap, none, moved), None);
            let release = vec![button(PointerButton::Middle, false, to, none)];
            assert_eq!(frame(&ctx, &keymap, none, release), ran, "to {to}");
        }
    }

    #[test]
    fn a_plain_back_button_reports_the_folder_history_it_hides() {
        let mut keymap = CommandKeymap::default();
        keymap
            .bind_mouse("view.toggle_grid", chord("MouseBack"), ShortcutScope::Global)
            .expect("binds");
        let found = crate::editor_keymap::conflicts(&keymap);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].keys, "MouseBack");
        keymap
            .bind_mouse("view.toggle_grid", chord("Ctrl+MouseBack"), ShortcutScope::Global)
            .expect("binds");
        assert!(crate::editor_keymap::conflicts(&keymap).is_empty());
    }
}
