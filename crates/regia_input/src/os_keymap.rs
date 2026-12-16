// SPDX-License-Identifier: MPL-2.0
//! The [`Keyboard`]'s layout lookups (ADR-14602): which physical keys type a logical key, the
//! prompt label of a physical key, and a generation counter that moves whenever the answers
//! change.
//!
//! The answers come from, in order of preference:
//!
//! 1. the active OS keymap ([`regia_platform::read_os_keymap`]), read on the first frame and
//!    again whenever a window gains focus (layouts are usually switched outside the app);
//! 2. a keymap learned from key presses: an unmodified, non-repeat press whose text disagrees
//!    with the current answer for that key corrects it (this also catches a switch the OS made
//!    while the window stayed focused);
//! 3. the [`KeyboardLayout`] preset ([`Keyboard::set_preset`], QWERTY by default).
//!
//! Bindings and device state never change: they stay physical. Only labels and reverse lookups
//! follow the layout.

use regia_app::prelude::*;
use regia_platform::{ButtonState, KeyboardInput, OsKeymap, WindowFocused};

use crate::{KeyCode, Keyboard, KeyboardLayout};

/// Where the [`Keyboard`]'s layout answers come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum KeymapSource {
    /// The [`KeyboardLayout`] preset (no OS keymap was read and no press disagreed with it).
    #[default]
    Preset,
    /// The OS keymap, possibly corrected by later key presses.
    Os,
    /// The preset corrected by key presses (no OS keymap could be read).
    Learned,
}

impl KeymapSource {
    /// Stable lowercase name for the agent protocol: `preset`, `os` or `learned`.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Preset => "preset",
            Self::Os => "os",
            Self::Learned => "learned",
        }
    }
}

/// Sent in `PreUpdate` ([`crate::InputSet::Devices`]) on the frame the [`Keyboard`]'s layout
/// answers changed: re-read labels for prompts and the rebinding UI.
#[derive(Message, Debug, Clone, PartialEq, Eq)]
pub struct KeyboardLayoutChanged {
    /// The new [`Keyboard::layout_generation`].
    pub generation: u64,
    /// The new [`Keyboard::layout_name`].
    pub name: Option<String>,
    /// The new [`Keyboard::layout_source`].
    pub source: KeymapSource,
}

/// The layout half of the [`Keyboard`] resource.
#[derive(Debug, Clone)]
pub(crate) struct LayoutState {
    keymap: Option<OsKeymap>,
    source: KeymapSource,
    preset: KeyboardLayout,
    generation: u64,
}

impl Default for LayoutState {
    fn default() -> Self {
        Self {
            keymap: None,
            source: KeymapSource::Preset,
            preset: KeyboardLayout::Qwerty,
            generation: 0,
        }
    }
}

/// Modifier keys whose being held changes the text a key types; a press under one of them says
/// nothing about the unmodified layout. `AltRight` is AltGr on most layouts.
const TEXT_MODIFIERS: [&str; 10] = [
    "ShiftLeft",
    "ShiftRight",
    "ControlLeft",
    "ControlRight",
    "AltLeft",
    "AltRight",
    "SuperLeft",
    "SuperRight",
    "MetaLeft",
    "MetaRight",
];

impl Keyboard {
    /// Every physical key that types `logical` with no modifier held in the active layout, in
    /// key order: `physical_keys("a")` is `[KeyQ]` on AZERTY and `[KeyA]` on QWERTY. Letters
    /// match either case; a dead key also matches its accent (`"^"`); a named key such as
    /// `"Backspace"` returns every key the OS maps to it (a Caps Lock remapped to Backspace
    /// too). Empty when no key types it.
    pub fn physical_keys(&self, logical: &str) -> Vec<KeyCode> {
        match &self.layout.keymap {
            Some(keymap) => keymap
                .physical_keys(logical)
                .into_iter()
                .map(KeyCode::new)
                .collect(),
            None => self.layout.preset.physical_keys(logical),
        }
    }

    /// The label to print for `key` in a prompt or the rebinding UI: the unmodified text it types
    /// in the active layout (lower case for letters, `"a"` for `KeyQ` on AZERTY), the accent of a
    /// dead key (`"^"`), or the OS name of a named key (`"Backspace"`). `None` when the layout
    /// says nothing about the key (function keys, a preset's modifiers); fall back to
    /// [`KeyCode::as_str`] there.
    pub fn label_of(&self, key: &KeyCode) -> Option<String> {
        match &self.layout.keymap {
            Some(keymap) => keymap
                .logical(key.as_str())
                .map(regia_platform::keymap::key_label),
            None => self.layout.preset.extended_key_label(key).map(str::to_lowercase),
        }
    }

    /// The raw logical key the OS (or learned) keymap gives `key`, in
    /// [`regia_platform::KeyboardInput::logical_key`] spelling (`"Dead(Some('^'))"` for a dead
    /// key). `None` without such a keymap or for a key it does not cover.
    pub fn logical_key(&self, key: &KeyCode) -> Option<&str> {
        self.layout.keymap.as_ref()?.logical(key.as_str())
    }

    /// A counter that grows every time the layout answers change (a new OS keymap, a learned
    /// key, a new preset in use). Cache labels with it and rebuild them when it moves; a
    /// [`KeyboardLayoutChanged`] message is sent on the same frame.
    pub fn layout_generation(&self) -> u64 {
        self.layout.generation
    }

    /// The active layout's display name: the OS name (`"French"`, `"German (Switzerland)"`)
    /// with an OS keymap, the preset name ([`KeyboardLayout::name`]) with a preset, `None` for a
    /// learned keymap or an OS that gave no name.
    pub fn layout_name(&self) -> Option<&str> {
        match self.layout.source {
            KeymapSource::Preset => Some(self.layout.preset.name()),
            KeymapSource::Os | KeymapSource::Learned => self.layout.keymap.as_ref()?.name(),
        }
    }

    /// Where the layout answers come from.
    pub fn layout_source(&self) -> KeymapSource {
        self.layout.source
    }

    /// The OS or learned keymap, if any.
    pub fn keymap(&self) -> Option<&OsKeymap> {
        self.layout.keymap.as_ref()
    }

    /// The preset used when there is no OS or learned keymap.
    pub fn preset(&self) -> KeyboardLayout {
        self.layout.preset
    }

    /// Uses `keymap` for every lookup (source [`KeymapSource::Os`]). Returns whether anything
    /// changed; the generation moves only then, so re-reading an unchanged OS layout is free.
    pub fn set_keymap(&mut self, keymap: OsKeymap) -> bool {
        if self.layout.source == KeymapSource::Os && self.layout.keymap.as_ref() == Some(&keymap) {
            return false;
        }
        self.layout.keymap = Some(keymap);
        self.layout.source = KeymapSource::Os;
        self.layout.generation += 1;
        true
    }

    /// Drops the OS or learned keymap and answers from the preset again. Returns whether a
    /// keymap was dropped.
    pub fn clear_keymap(&mut self) -> bool {
        if self.layout.keymap.take().is_none() {
            return false;
        }
        self.layout.source = KeymapSource::Preset;
        self.layout.generation += 1;
        true
    }

    /// Sets the fallback preset. Returns whether the answers changed: the generation moves only
    /// when the preset is in use (no OS or learned keymap) and differs.
    pub fn set_preset(&mut self, preset: KeyboardLayout) -> bool {
        if self.layout.preset == preset {
            return false;
        }
        self.layout.preset = preset;
        if self.layout.keymap.is_some() {
            return false;
        }
        self.layout.generation += 1;
        true
    }

    /// Corrects the keymap from an unmodified press: `physical` typed `logical`. Returns whether
    /// the answer for the key changed.
    pub(crate) fn learn(&mut self, physical: &str, logical: &str) -> bool {
        let Some(logical) = learnable(physical, logical) else {
            return false;
        };
        if TEXT_MODIFIERS
            .iter()
            .any(|modifier| self.held.contains(*modifier))
        {
            return false;
        }
        let current = self.label_source(physical);
        if let Some(current) = &current {
            if same_key_text(current, &logical) {
                return false;
            }
            // Caps Lock on a layout whose number row types symbols (AZERTY) shifts the digit
            // row only: the digit is the shifted level, not a new layout.
            let digit = |text: &str| text.len() == 1 && text.as_bytes()[0].is_ascii_digit();
            if physical.starts_with("Digit") && digit(&logical) && !digit(current) {
                return false;
            }
        }
        if self.layout.keymap.is_none() {
            self.layout.source = KeymapSource::Learned;
            self.layout.keymap = Some(preset_keymap(self.layout.preset));
        }
        let Some(keymap) = self.layout.keymap.as_mut() else {
            return false;
        };
        if keymap.set_logical(physical, logical) {
            self.layout.generation += 1;
            true
        } else {
            false
        }
    }

    /// The current raw answer for `physical`: the keymap's logical key, else the preset label.
    fn label_source(&self, physical: &str) -> Option<String> {
        match &self.layout.keymap {
            Some(keymap) => keymap.logical(physical).map(str::to_owned),
            None => self
                .layout
                .preset
                .extended_key_label(&KeyCode::new(physical))
                .map(str::to_lowercase),
        }
    }
}

/// The preset as a keymap with lower-case labels, the seed of a learned keymap.
fn preset_keymap(preset: KeyboardLayout) -> OsKeymap {
    let entries = preset
        .keys()
        .chain(preset.extended_keys())
        .map(|(label, physical)| regia_platform::KeymapEntry::new(physical, label.to_lowercase()))
        .collect();
    OsKeymap::new(None, entries)
}

/// The text a press teaches, or `None` when the press says nothing about the layout: synthetic
/// events that copy the physical name, named keys, empty or `Unidentified` keys, control text,
/// a dead key without an accent.
/// Letters are stored in lower case (Caps Lock reports upper case for the same key).
fn learnable(physical: &str, logical: &str) -> Option<String> {
    if physical.is_empty() || logical == physical {
        return None;
    }
    if logical.starts_with("Dead(") {
        // A dead key teaches its accent; `Dead(None)` (no accent reported) says nothing.
        let has_accent = regia_platform::keymap::key_label(logical) != logical;
        return has_accent.then(|| logical.to_owned());
    }
    let mut chars = logical.chars();
    let only = chars.next()?;
    if chars.next().is_some() || only.is_control() {
        return None;
    }
    let mut lower = only.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(lower), None) => Some(lower.to_string()),
        _ => Some(logical.to_owned()),
    }
}

/// Whether two logical keys type the same key text: equal, equal ignoring case, or a dead key
/// and its accent.
fn same_key_text(current: &str, learned: &str) -> bool {
    current == learned
        || current.to_lowercase() == learned.to_lowercase()
        || regia_platform::keymap::key_label(current) == regia_platform::keymap::key_label(learned)
}

/// Folds one keyboard message into the learned layout (called from [`crate::update_keyboard`]
/// before the press is recorded, so the key itself is not yet held).
pub(crate) fn learn_from(keyboard: &mut Keyboard, input: &KeyboardInput) {
    if input.state == ButtonState::Pressed && !input.repeat {
        keyboard.learn(&input.physical_key, &input.logical_key);
    }
}

/// `PreUpdate` (set [`crate::InputSet::Devices`], before [`crate::update_keyboard`]): reads the OS
/// keymap ([`regia_platform::read_os_keymap`]) on the first frame and whenever a window gains
/// focus, and installs it with [`Keyboard::set_keymap`] (the generation moves only when it
/// differs). An OS without a keymap query (iOS, the web) leaves the keyboard as it is.
///
/// Pinned to the main thread: macOS answers the input-source query only there.
#[tracing::instrument(target = "regia_input", level = "trace", skip_all)]
pub fn refresh_os_keymap(
    _main: NonSendMarker,
    mut keyboard: ResMut<Keyboard>,
    mut focus: MessageReader<WindowFocused>,
    mut started: Local<bool>,
) {
    let gained = focus
        .read()
        .fold(false, |gained, message| gained | message.focused);
    if *started && !gained {
        return;
    }
    *started = true;
    if let Some(keymap) = regia_platform::read_os_keymap() {
        let changed = keyboard.bypass_change_detection().set_keymap(keymap);
        if changed {
            keyboard.set_changed();
            tracing::info!(
                target: "regia_input",
                "keyboard layout: {}",
                keyboard.layout_name().unwrap_or("unnamed")
            );
        }
    }
}

/// `PreUpdate` (set [`crate::InputSet::Devices`], after [`crate::update_keyboard`]): sends
/// [`KeyboardLayoutChanged`] when [`Keyboard::layout_generation`] moved since the last frame,
/// whoever moved it (the OS refresh, a learned key, game code).
pub fn announce_keyboard_layout(
    keyboard: Res<Keyboard>,
    mut announced: Local<u64>,
    mut changed: MessageWriter<KeyboardLayoutChanged>,
) {
    let generation = keyboard.layout_generation();
    if generation == *announced {
        return;
    }
    *announced = generation;
    changed.write(KeyboardLayoutChanged {
        generation,
        name: keyboard.layout_name().map(str::to_owned),
        source: keyboard.layout_source(),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn learnable_keeps_text_and_dead_keys_only() {
        assert_eq!(learnable("KeyQ", "A").as_deref(), Some("a"));
        assert_eq!(
            learnable("BracketLeft", "Dead(Some('^'))").as_deref(),
            Some("Dead(Some('^'))")
        );
        assert_eq!(learnable("KeyW", "KeyW"), None);
        assert_eq!(learnable("KeyW", ""), None);
        assert_eq!(learnable("Enter", "Enter"), None);
        assert_eq!(learnable("CapsLock", "Backspace"), None);
        assert_eq!(learnable("KeyQ", "\u{1}"), None);
        // `ß` upper-cases to two letters but lower-cases to itself.
        assert_eq!(learnable("Minus", "ß").as_deref(), Some("ß"));
    }

    #[test]
    fn a_press_matching_the_preset_teaches_nothing() {
        let mut keyboard = Keyboard::default();
        assert!(!keyboard.learn("KeyW", "w"));
        assert!(!keyboard.learn("KeyW", "W"));
        assert_eq!(keyboard.layout_source(), KeymapSource::Preset);
        assert_eq!(keyboard.layout_generation(), 0);
    }

    #[test]
    fn a_press_disagreeing_with_the_preset_learns_on_top_of_it() {
        let mut keyboard = Keyboard::default();
        assert!(keyboard.learn("KeyQ", "a"));
        assert_eq!(keyboard.layout_source(), KeymapSource::Learned);
        assert_eq!(keyboard.layout_generation(), 1);
        assert_eq!(
            keyboard.physical_keys("a"),
            vec![KeyCode::new("KeyQ"), KeyCode::new("KeyA")]
        );
        assert_eq!(keyboard.label_of(&KeyCode::new("KeyW")).as_deref(), Some("w"));
        assert_eq!(keyboard.layout_name(), None);
    }

    #[test]
    fn a_modifier_or_a_shifted_digit_teaches_nothing() {
        let mut keyboard = Keyboard::default();
        keyboard.set_preset(KeyboardLayout::Azerty);
        keyboard.held.insert(KeyCode::new("AltRight"));
        assert!(!keyboard.learn("KeyE", "€"));
        keyboard.held.clear();
        // The AZERTY preset labels the digit row with its digits, the shifted level.
        assert!(keyboard.learn("Digit1", "&"));
        assert!(!keyboard.learn("Digit1", "1"));
        assert_eq!(keyboard.label_of(&KeyCode::new("Digit1")).as_deref(), Some("&"));
    }

    #[test]
    fn a_dead_key_without_an_accent_or_in_another_spelling_keeps_the_os_answer() {
        assert_eq!(learnable("BracketLeft", "Dead(None)"), None);
        let mut keyboard = Keyboard::default();
        keyboard.set_keymap(OsKeymap::new(
            Some("French".into()),
            vec![regia_platform::KeymapEntry::new("BracketLeft", "Dead(Some('^'))")],
        ));
        let generation = keyboard.layout_generation();
        assert!(!keyboard.learn("BracketLeft", "Dead(None)"));
        // winit on Android reports the dead key as its combining mark.
        assert!(!keyboard.learn("BracketLeft", "Dead(Some('\\u{302}'))"));
        assert_eq!(keyboard.layout_generation(), generation);
        let key = KeyCode::new("BracketLeft");
        assert_eq!(keyboard.label_of(&key).as_deref(), Some("^"));
        assert_eq!(keyboard.logical_key(&key), Some("Dead(Some('^'))"));
    }

    #[test]
    fn a_dead_key_matches_its_accent() {
        assert!(same_key_text("Dead(Some('^'))", "^"));
        assert!(same_key_text("A", "a"));
        assert!(!same_key_text("a", "q"));
    }
}
