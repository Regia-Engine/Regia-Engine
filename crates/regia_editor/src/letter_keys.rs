// SPDX-License-Identifier: MPL-2.0
//! Letter shortcuts by key position, with the labels of the active keyboard layout (ADR-16754).
//!
//! The editor's single-letter keys are chosen for where they sit: W/A/S/D under the left hand to
//! fly, Q/W/E/R in a row for the gizmo. On AZERTY, QWERTZ and Dvorak those letters are printed
//! elsewhere. [`LetterKeysPlugin`] is an egui input hook that turns the key of each press into the
//! key at the same position of a US keyboard ([`letter_key`]) before egui reads the frame's input,
//! so every panel, the shortcut dispatcher and the held keys agree. Text input is a separate event
//! and is never changed. Chords with the primary modifier keep the printed letter: Ctrl+Z is the
//! key labeled Z in every application, and egui's own text editing reads it that way.
//!
//! Menus, tooltips and the palette name the key the user has to press: [`KeyboardLabels`] holds
//! what each position prints, read from the OS when the window opens or gains focus
//! ([`refresh_labels`]) and corrected by the presses the hook sees. The keymap file and the agent
//! protocol keep US key names on every layout.
//!
//! Agent surface: `editor.keyboard_labels`, and the `label` and `letter_positions` fields of
//! `editor.keymap_match` (`book/agents/keyboard-and-palette.md`).

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};

use egui::Key;
use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::command_palette::{CommandDef, CommandKeymap, KeyChord};
use crate::viewport_agent::Handler;

/// The preference that matches letter shortcuts by key position (`true` by default).
pub const LETTER_POSITIONS_PREF: &str = "keymap.letter_positions";

/// Whether letter shortcuts match by key position ([`LETTER_POSITIONS_PREF`]). On when the world
/// has no preferences.
#[must_use]
pub fn letter_positions(world: &World) -> bool {
    world
        .get_resource::<crate::editor_prefs::EditorPreferences>()
        .is_none_or(|prefs| prefs.bool(LETTER_POSITIONS_PREF))
}

/// Whether `key` is one of the letters A to Z.
#[must_use]
pub fn is_letter(key: Key) -> bool {
    let name = key.name().as_bytes();
    name.len() == 1 && name[0].is_ascii_uppercase()
}

/// Whether `key` is a punctuation key whose position a layout may give to a letter (AZERTY prints
/// `,` where a US keyboard has M, and `;` where it has the comma), so it has to follow its
/// position together with the letters or two keys would mean the same one.
fn is_letter_neighbor(key: Key) -> bool {
    matches!(key, Key::Comma | Key::Period | Key::Semicolon)
}

/// The key a press stands for when letter shortcuts match by position.
///
/// `key` is the printed key the layout produced and `position` the key at the same place of a US
/// keyboard. Without the primary modifier or Control: a letter position gives that letter, a
/// printed letter at another position gives the position's key, and the comma, period and semicolon
/// positions give their own key while Shift is up (Shift makes other symbols of them). Any other
/// press, and one without a position, keeps the printed key.
#[must_use]
pub fn letter_key(key: Key, position: Option<Key>, modifiers: egui::Modifiers) -> Key {
    let Some(position) = position else {
        return key;
    };
    if modifiers.ctrl || modifiers.command || modifiers.mac_cmd {
        return key;
    }
    let by_position =
        is_letter(position) || is_letter(key) || (is_letter_neighbor(position) && !modifiers.shift);
    if by_position { position } else { key }
}

// ---------------------------------------------------------------------------------------------
// The input hook

/// The egui input hook that applies [`letter_key`] to a frame's key events.
///
/// The key a press was given is kept until that position is released, so a modifier pressed or
/// released in between cannot leave a key held. `sync` installs it and tells it the setting.
#[derive(Debug, Default)]
pub struct LetterKeysPlugin {
    enabled: bool,
    /// The key given to each held position, per window.
    held: HashMap<(egui::ViewportId, Key), Key>,
    /// `(position, printed letter)` pairs seen since the last [`sync`].
    seen: Vec<(Key, Key)>,
}

impl LetterKeysPlugin {
    fn rewrite(&mut self, input: &mut egui::RawInput) {
        let viewport = input.viewport_id;
        if !input.focused {
            self.held.retain(|(window, _), _| *window != viewport);
        }
        let mut index = 0;
        while index < input.events.len() {
            let mut release = None;
            if let egui::Event::Key {
                key,
                physical_key: Some(position),
                pressed,
                modifiers,
                ..
            } = &mut input.events[index]
            {
                let slot = (viewport, *position);
                if *pressed {
                    // Option on macOS and AltGr produce other symbols than the key's label.
                    if is_letter(*key) && !modifiers.alt {
                        let pair = (*position, *key);
                        if !self.seen.contains(&pair) {
                            self.seen.push(pair);
                        }
                    }
                    if self.enabled {
                        *key = letter_key(*key, Some(*position), *modifiers);
                    }
                    release =
                        self.held
                            .insert(slot, *key)
                            .filter(|old| old != key)
                            .map(|old| egui::Event::Key {
                                key: old,
                                physical_key: Some(*position),
                                pressed: false,
                                repeat: false,
                                modifiers: *modifiers,
                            });
                } else if let Some(given) = self.held.remove(&slot) {
                    *key = given;
                } else if self.enabled {
                    *key = letter_key(*key, Some(*position), *modifiers);
                }
            }
            // An auto-repeat that changed keys (Ctrl went down meanwhile) lets the old one go.
            if let Some(release) = release {
                input.events.insert(index, release);
                index += 1;
            }
            index += 1;
        }
    }
}

impl egui::Plugin for LetterKeysPlugin {
    fn debug_name(&self) -> &'static str {
        "regia_letter_keys"
    }

    fn input_hook(&mut self, _ctx: &egui::Context, input: &mut egui::RawInput) {
        let _span = tracing::trace_span!("editor.letter_keys").entered();
        self.rewrite(input);
    }
}

/// Installs the input hook in `ctx` (once), gives it the setting, takes the printed letters it saw
/// into [`KeyboardLabels`] and makes the labels current for the shortcuts drawn this frame.
pub(crate) fn sync(ctx: &egui::Context, world: &mut World) {
    ctx.add_plugin(LetterKeysPlugin::default());
    let enabled = letter_positions(world);
    let seen = ctx
        .with_plugin(|plugin: &mut LetterKeysPlugin| {
            plugin.enabled = enabled;
            std::mem::take(&mut plugin.seen)
        })
        .unwrap_or_default();
    if !seen.is_empty() {
        let mut labels = world.get_resource_or_insert_with(KeyboardLabels::default);
        for (position, printed) in seen {
            if labels.would_learn(position, printed) {
                labels.learn(position, printed);
            }
        }
    }
    let rule = LabelRule::of(world);
    DRAWN.with_borrow_mut(|drawn| {
        if *drawn != rule {
            *drawn = rule;
        }
    });
}

// ---------------------------------------------------------------------------------------------
// Labels

/// What each key of the user's keyboard prints, by US position.
#[derive(Resource, Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyboardLabels {
    /// The OS layout's name (`French`), when the OS gave one.
    layout: Option<String>,
    from_os: bool,
    learned: bool,
    labels: BTreeMap<Key, String>,
}

impl KeyboardLabels {
    /// The labels of an OS keyboard layout.
    ///
    /// A key that prints a letter of another script than Latin keeps its US name: those keyboards
    /// print both letters, and Ctrl shortcuts are read by the Latin one.
    #[must_use]
    pub fn from_layout(keymap: &regia_platform::OsKeymap) -> Self {
        let labels = keymap
            .entries()
            .iter()
            .filter_map(|entry| {
                let position = Key::from_name(entry.physical())?;
                Some((position, printed_label(&entry.label())?))
            })
            .collect();
        Self {
            layout: keymap.name().map(str::to_owned),
            from_os: true,
            learned: false,
            labels,
        }
    }

    /// The layout's name, when the OS gave one.
    #[must_use]
    pub fn layout(&self) -> Option<&str> {
        self.layout.as_deref()
    }

    /// Where the labels come from: `os`, `presses` (no OS table, letters seen in key presses) or
    /// `none`.
    #[must_use]
    pub fn source(&self) -> &'static str {
        if self.from_os {
            "os"
        } else if self.learned {
            "presses"
        } else {
            "none"
        }
    }

    /// What the key at US position `position` prints, spelled the way shortcuts are (`A`, `Comma`).
    #[must_use]
    pub fn label(&self, position: Key) -> Option<&str> {
        self.labels.get(&position).map(String::as_str)
    }

    /// Whether a press of `printed` at `position` says something the table does not have. A press
    /// that reports its own position is no news unless the table has another Latin letter there:
    /// the windowing backend also reports the position when the printed character is not a key name.
    fn would_learn(&self, position: Key, printed: Key) -> bool {
        match self.label(position) {
            Some(label) if label == printed.name() => false,
            Some(label) => position != printed || Key::from_name(label).is_some_and(is_letter),
            None => position != printed,
        }
    }

    /// Records that the key at `position` prints `printed`.
    fn learn(&mut self, position: Key, printed: Key) {
        self.learned = true;
        self.labels.insert(position, printed.name().to_owned());
    }
}

/// The label of a printed character: letters in upper case, characters that are keys of their own
/// by the key's name (`,` is `Comma`, as in the keymap file), others as they are. `None` for a
/// named key and for a letter of a non-Latin script.
fn printed_label(text: &str) -> Option<String> {
    let mut chars = text.chars();
    let (Some(printed), None) = (chars.next(), chars.next()) else {
        return None;
    };
    // The Latin blocks end at U+024F; U+1E00 to U+1EFF are the Latin letters with more accents.
    let latin = printed <= '\u{24f}' || ('\u{1e00}'..='\u{1eff}').contains(&printed);
    if printed.is_control() || (printed.is_alphabetic() && !latin) {
        return None;
    }
    if printed.is_alphabetic() {
        let upper = printed.to_uppercase().collect::<String>();
        // `ß` has no single upper-case letter.
        return Some(if upper.chars().count() == 1 {
            upper
        } else {
            printed.to_string()
        });
    }
    Some(Key::from_name(text).map_or_else(|| text.to_owned(), |key| key.name().to_owned()))
}

/// Reads the OS keyboard layout into [`KeyboardLabels`]. Without an OS table the labels learned
/// from presses stay. Call it when a window opens or gains focus, never per frame; on macOS from
/// the main thread.
pub fn refresh_labels(world: &mut World) {
    if let Some(keymap) = regia_platform::read_os_keymap() {
        world.insert_resource(KeyboardLabels::from_layout(&keymap));
    }
}

/// How shortcuts are labeled: the table and which chords follow a position.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LabelRule {
    pub(crate) labels: KeyboardLabels,
    /// [`LETTER_POSITIONS_PREF`].
    pub(crate) letters: bool,
    /// [`crate::editor_keymap::PHYSICAL_KEYS_PREF`].
    pub(crate) physical: bool,
}

thread_local! {
    // The rule for the shortcuts drawn on this (the UI) thread: labels are formatted in many
    // places that have neither the world nor the egui context.
    static DRAWN: RefCell<LabelRule> = RefCell::new(LabelRule::default());
}

impl LabelRule {
    /// The rule of the editor's world.
    pub(crate) fn of(world: &World) -> Self {
        Self {
            labels: world
                .get_resource::<KeyboardLabels>()
                .cloned()
                .unwrap_or_default(),
            letters: letter_positions(world),
            physical: crate::editor_keymap::physical_keys(world),
        }
    }

    /// The label of the key that fires `chord`, or `None` when it is the chord's own key name.
    /// `dispatched` is whether the shortcut dispatcher matches the chord, the only reader that
    /// follows [`crate::editor_keymap::PHYSICAL_KEYS_PREF`].
    fn key_label(&self, chord: KeyChord, dispatched: bool) -> Option<&str> {
        let label = self.labels.label(chord.key)?;
        let by_position = if self.physical && dispatched {
            true
        } else if !self.letters || chord.command {
            false
        } else {
            is_letter(chord.key)
                || (is_letter_neighbor(chord.key) && !chord.shift)
                || Key::from_name(label).is_some_and(is_letter)
        };
        (by_position && label != chord.key.name()).then_some(label)
    }

    /// `text` (one shortcut, or several joined by ` / ` or `, `) with the keys the layout prints.
    /// Text that is not a shortcut stays as it is.
    pub(crate) fn relabel(&self, text: &str, dispatched: bool) -> String {
        for separator in [" / ", ", "] {
            if text.contains(separator) {
                return text
                    .split(separator)
                    .map(|part| self.relabel(part, dispatched))
                    .collect::<Vec<_>>()
                    .join(separator);
            }
        }
        let Some(label) = KeyChord::parse(text).and_then(|chord| self.key_label(chord, dispatched)) else {
            return text.to_owned();
        };
        match text.rfind('+') {
            Some(plus) => format!("{}{label}", &text[..=plus]),
            None => label.to_owned(),
        }
    }
}

/// `text` with the keys the user's layout prints, for a shortcut the dispatcher matches.
pub(crate) fn drawn_shortcut(text: &str) -> String {
    DRAWN.with_borrow(|rule| rule.relabel(text, true))
}

/// `text` with the keys the user's layout prints, for a shortcut a panel reads itself.
pub(crate) fn drawn_panel_shortcut(text: &str) -> String {
    DRAWN.with_borrow(|rule| rule.relabel(text, false))
}

/// The shortcut of a command as menus, tooltips and the palette draw it: the key the user has to
/// press on their layout, in the OS's notation, with the mouse shortcut after it when there is one.
/// Empty when the command has none.
#[must_use]
pub fn command_shortcut(keymap: &CommandKeymap, def: &CommandDef) -> String {
    let keys = keymap.shortcut_of(def);
    let dispatched = keymap.bindings.contains_key(def.id) || crate::editor_keymap::is_dispatched(def.id);
    let keys = if dispatched {
        drawn_shortcut(&keys)
    } else {
        drawn_panel_shortcut(&keys)
    };
    let keys = crate::os_input::display_shortcut(&keys, crate::os_input::KeyOs::host());
    match keymap.mouse.get(def.id) {
        Some(mouse) if keys.is_empty() => mouse.chord.drawn(),
        Some(mouse) => format!("{keys} / {}", mouse.chord.drawn()),
        None => keys,
    }
}

// ---------------------------------------------------------------------------------------------
// Agent surface

/// `editor.keyboard_labels`: the layout and what each position prints.
fn keyboard_labels(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let rule = LabelRule::of(world);
    let labels = rule
        .labels
        .labels
        .iter()
        .map(|(position, label)| (position.name().to_owned(), json!(label)))
        .collect::<serde_json::Map<_, _>>();
    Ok(json!({
        "layout": rule.labels.layout(),
        "source": rule.labels.source(),
        "letter_positions": rule.letters,
        "physical_keys": rule.physical,
        "labels": labels,
    }))
}

/// The module's agent methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.keyboard_labels",
            tool: "keyboard_labels",
            description: "The user's keyboard layout and what each key prints, by US key position. source is os (the OS layout table, read when the window opens or gains focus), presses (no table: letters seen in key presses) or none. letter_positions is the keymap.letter_positions preference (letter shortcuts without Ctrl or Cmd match by position), physical_keys the keymap.physical_keys preference (every dispatched shortcut does). labels maps a US key name to the printed key when it is known, such as Q to A on AZERTY.",
            params: &[],
            result: "{ layout, source, letter_positions, physical_keys, labels }",
            mutating: false,
            permission: Permission::Read,
        },
        keyboard_labels as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::Modifiers;
    use regia_platform::{KeymapEntry, OsKeymap};

    fn layout(name: &str, entries: &[(&str, &str)]) -> KeyboardLabels {
        KeyboardLabels::from_layout(&OsKeymap::new(
            Some(name.to_owned()),
            entries
                .iter()
                .map(|(physical, logical)| KeymapEntry::new(*physical, *logical))
                .collect(),
        ))
    }

    fn azerty() -> KeyboardLabels {
        layout(
            "French",
            &[
                ("KeyQ", "a"),
                ("KeyA", "q"),
                ("KeyW", "z"),
                ("KeyZ", "w"),
                ("KeyE", "e"),
                ("KeyM", ","),
                ("Semicolon", "m"),
                ("Comma", ";"),
                ("Digit2", "é"),
                ("Minus", ")"),
                ("BracketLeft", "Dead(Some('^'))"),
                ("Tab", "Tab"),
            ],
        )
    }

    fn rule(labels: KeyboardLabels) -> LabelRule {
        LabelRule {
            labels,
            letters: true,
            physical: false,
        }
    }

    #[test]
    fn letters_follow_their_position_and_primary_chords_the_label() {
        let none = Modifiers::NONE;
        // AZERTY: the key at Q prints A.
        assert_eq!(letter_key(Key::A, Some(Key::Q), none), Key::Q);
        assert_eq!(letter_key(Key::A, Some(Key::Q), Modifiers::SHIFT), Key::Q);
        assert_eq!(letter_key(Key::A, Some(Key::Q), Modifiers::ALT), Key::Q);
        for primary in [Modifiers::CTRL, Modifiers::COMMAND, Modifiers::MAC_CMD] {
            assert_eq!(letter_key(Key::A, Some(Key::Q), primary), Key::A, "{primary:?}");
        }
        // AZERTY's M sits on the semicolon position, its comma on M.
        assert_eq!(letter_key(Key::M, Some(Key::Semicolon), none), Key::Semicolon);
        assert_eq!(letter_key(Key::Comma, Some(Key::M), none), Key::M);
        assert_eq!(letter_key(Key::Semicolon, Some(Key::Comma), none), Key::Comma);
        // Dvorak prints Z on the slash position.
        assert_eq!(letter_key(Key::Z, Some(Key::Slash), none), Key::Slash);
        // A US keyboard is unchanged, with Shift's symbols too.
        for (key, position, modifiers) in [
            (Key::Q, Key::Q, none),
            (Key::Comma, Key::Comma, none),
            (Key::Colon, Key::Semicolon, Modifiers::SHIFT),
            (Key::Questionmark, Key::Slash, Modifiers::SHIFT),
            (Key::Plus, Key::Equals, Modifiers::SHIFT),
            (Key::F5, Key::F5, none),
        ] {
            assert_eq!(letter_key(key, Some(position), modifiers), key);
        }
        assert_eq!(letter_key(Key::A, None, none), Key::A);
    }

    fn press(key: Key, position: Key, pressed: bool, modifiers: Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(position),
            pressed,
            repeat: false,
            modifiers,
        }
    }

    fn keys(input: &egui::RawInput) -> Vec<(Key, bool)> {
        input
            .events
            .iter()
            .filter_map(|event| match event {
                egui::Event::Key { key, pressed, .. } => Some((*key, *pressed)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_held_position_keeps_its_key_until_release() {
        let mut plugin = LetterKeysPlugin {
            enabled: true,
            ..LetterKeysPlugin::default()
        };
        let mut run = |events: Vec<egui::Event>, focused: bool| {
            let mut input = egui::RawInput {
                events,
                focused,
                ..egui::RawInput::default()
            };
            plugin.rewrite(&mut input);
            keys(&input)
        };
        let none = Modifiers::NONE;
        // Ctrl goes down between press and release: the release still names Q.
        assert_eq!(
            run(vec![press(Key::A, Key::Q, true, none)], true),
            [(Key::Q, true)]
        );
        assert_eq!(
            run(vec![press(Key::A, Key::Q, false, Modifiers::COMMAND)], true),
            [(Key::Q, false)]
        );
        // An auto-repeat that turned into the printed key releases the old key first.
        run(vec![press(Key::A, Key::Q, true, none)], true);
        assert_eq!(
            run(vec![press(Key::A, Key::Q, true, Modifiers::COMMAND)], true),
            [(Key::Q, false), (Key::A, true)]
        );
        assert_eq!(
            run(vec![press(Key::A, Key::Q, false, none)], true),
            [(Key::A, false)]
        );
        // Focus loss forgets what was held.
        run(vec![press(Key::A, Key::Q, true, Modifiers::COMMAND)], true);
        run(Vec::new(), false);
        assert_eq!(
            run(vec![press(Key::A, Key::Q, false, none)], true),
            [(Key::Q, false)]
        );
    }

    #[test]
    fn typed_text_is_not_changed_and_the_setting_turns_the_hook_off() {
        let events = vec![
            press(Key::A, Key::Q, true, Modifiers::NONE),
            egui::Event::Text("a".to_owned()),
        ];
        for (enabled, key) in [(true, Key::Q), (false, Key::A)] {
            let mut plugin = LetterKeysPlugin {
                enabled,
                ..LetterKeysPlugin::default()
            };
            let mut input = egui::RawInput {
                events: events.clone(),
                ..egui::RawInput::default()
            };
            plugin.rewrite(&mut input);
            assert_eq!(keys(&input), [(key, true)]);
            assert_eq!(input.events[1], egui::Event::Text("a".to_owned()));
            assert_eq!(plugin.seen, [(Key::Q, Key::A)]);
        }
    }

    #[test]
    fn a_shortcut_shows_the_key_the_layout_prints() {
        let rule = rule(azerty());
        for (shortcut, shown) in [
            ("Q", "A"),
            ("Shift+W", "Shift+Z"),
            ("Alt+Q", "Alt+A"),
            ("M", "Comma"),
            ("Semicolon", "M"),
            ("Comma", "Semicolon"),
            ("E", "E"),
            // The printed letter decides with the primary modifier held.
            ("Ctrl+Q", "Ctrl+Q"),
            ("Ctrl+Shift+W", "Ctrl+Shift+W"),
            // Not letters, so the printed key decides.
            ("2", "2"),
            ("Minus", "Minus"),
            ("F5", "F5"),
            ("Q / Ctrl+Q", "A / Ctrl+Q"),
            ("Ctrl+Click", "Ctrl+Click"),
            ("", ""),
        ] {
            assert_eq!(rule.relabel(shortcut, true), shown, "{shortcut}");
        }
        let physical = LabelRule {
            physical: true,
            ..rule.clone()
        };
        assert_eq!(physical.relabel("Ctrl+Q", true), "Ctrl+A");
        assert_eq!(physical.relabel("Ctrl+Q", false), "Ctrl+Q");
        assert_eq!(physical.relabel("Ctrl+OpenBracket", true), "Ctrl+^");
        let off = LabelRule {
            letters: false,
            ..rule
        };
        assert_eq!(off.relabel("Q", true), "Q");
    }

    #[test]
    fn a_press_corrects_the_table_only_when_it_says_something_new() {
        let mut labels = KeyboardLabels::default();
        assert_eq!(labels.source(), "none");
        assert!(!labels.would_learn(Key::Q, Key::Q));
        assert!(labels.would_learn(Key::Q, Key::A));
        labels.learn(Key::Q, Key::A);
        assert_eq!((labels.label(Key::Q), labels.source()), (Some("A"), "presses"));
        // The user went back to a US layout.
        assert!(labels.would_learn(Key::Q, Key::Q));
        // The key prints a letter egui has no key for, so the press reports its position.
        let bepo = layout("Bepo", &[("KeyW", "é"), ("KeyQ", "b")]);
        assert_eq!(bepo.label(Key::W), Some("É"));
        assert!(!bepo.would_learn(Key::W, Key::W));
        // Another script keeps the US names.
        let russian = layout("Russian", &[("KeyQ", "й"), ("Comma", "б")]);
        assert_eq!(russian.label(Key::Q), None);
        assert_eq!(rule(russian).relabel("Q", true), "Q");
    }

    #[test]
    fn the_palette_frame_draws_the_layout_s_key_and_the_protocol_keeps_the_us_name() {
        let mut app = regia_app::App::new();
        app.world_mut().insert_resource(azerty());
        let ctx = egui::Context::default();
        let world = app.world_mut();
        ctx.run_ui(egui::RawInput::default(), |ui| {
            crate::command_palette::show(ui.ctx(), world, false);
        })
        .textures_delta
        .clear();
        let shown = crate::os_input::host_shortcut("Q");
        let menu = crate::os_input::host_text("Fly (Shift+W)");
        let reply = keyboard_labels(world, &json!({}));
        // The next test on this thread starts without a layout.
        world.remove_resource::<KeyboardLabels>();
        sync(&ctx, world);
        assert_eq!(shown, "A");
        assert_eq!(
            menu,
            crate::os_input::display_text("Fly (Shift+Z)", crate::os_input::KeyOs::host())
        );
        assert_eq!(crate::os_input::host_shortcut("Q"), "Q");
        let reply = reply.unwrap_or_default();
        assert_eq!(reply["layout"], "French");
        assert_eq!(reply["source"], "os");
        assert_eq!(reply["letter_positions"], true);
        assert_eq!(reply["labels"]["Q"], "A");
        assert_eq!(reply["labels"].get("Tab"), None);
    }
}
