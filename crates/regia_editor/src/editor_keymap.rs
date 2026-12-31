// SPDX-License-Identifier: MPL-2.0
//! Keymap persistence and editing (ADR-2321, completing ADR-2045's session-only rebinding): the user
//! shortcuts of [`CommandKeymap`] saved per user, conflict detection, import and export.
//!
//! The file is `<user config>/regia/editor_keymap.ron` (and any exported copy):
//!
//! ```ron
//! (
//!     format_version: 2,
//!     bindings: { "view.toggle_grid": "Ctrl+G", "view.frame_selection": "Alt+F" },
//!     mouse: { "view.toggle_grid": "Ctrl+MouseBack" },
//! )
//! ```
//!
//! `mouse` holds the mouse shortcuts ([`crate::mouse_shortcuts`]) under the same keys; version 1 had
//! none, so a version 1 file reads as it is and is written as version 2 at the next change.
//!
//! Chords use [`KeyChord::label`]'s spelling (`Ctrl` is Cmd on macOS). Reading keeps bindings of
//! command ids this build does not know (they are written back, so a newer editor's bindings
//! survive), drops chords that do not parse or are reserved, and when two commands claim one chord
//! keeps the first in key order and reports the other ([`KeymapProblem`]).
//!
//! [`conflicts`] lists the user chords that shadow a built-in shortcut of another command (the user
//! shortcut wins while it is bound) or a fixed editor key. Import merges into or replaces the
//! current keymap ([`ImportMode`]); a dry run reports without changing anything.
//!
//! The agent surface is `editor.keymap_get`, `editor.keymap_bind`, `editor.keymap_import`,
//! `editor.keymap_export` and `editor.keymap_reset` (`book/agents/editor-preferences.md`).
//!
//! Scoped shortcuts (ADR-7767): a user binding has a [`ShortcutScope`]. The dispatcher
//! ([`dispatch_order`]) tries the bindings of the focused panel's scope first, then the global ones;
//! while a text field has the keyboard only text-scope bindings run. The same chord may be bound in
//! two different non-global scopes; [`conflicts`] reports a clash only inside one scope or against a
//! global binding. The safety keys ([`SAFETY_KEYS`]: Escape stops play, Ctrl+S saves, Ctrl+Z and
//! Ctrl+Y / Ctrl+Shift+Z undo and redo) are global: binding one in a scope is refused
//! (`shortcut_safety_key`). In both tables of the file a scoped binding's key is
//! `"<scope>:<command id>"` (`"viewport:view.toggle_grid"`); an older editor keeps such a key as an
//! unknown command and writes it back unchanged.
//!
//! Presets (ADR-7767): named keymaps in `<user config>/regia/keymaps/<name>.editor_keymap.ron`
//! (the same shape), plus the built-in `Default` (no user shortcuts) and `Laptop`
//! ([`LAPTOP_PRESET`]). Applying one replaces the current keymap at once, without a restart.
//!
//! [`lookup`] lists every command a chord runs, in any scope, built-in or user ("Press a key…" in
//! the Keymap tab, `editor.keymap_lookup`); [`key_states`] colors the drawn keyboard map.
//!
//! Extension shortcuts: extensions register commands, not chords; when the extension merge (job
//! 3262) adds extension commands, their default chord and scope go through [`CommandKeymap::bind_in`]
//! so the same scope and safety rules apply. This is the registration point.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};

use crate::command_palette::{BindError, COMMANDS, CommandKeymap, HOLD_COMMANDS, KeyChord, find};
use crate::editor_prefs::EditorConfigPaths;
use crate::mouse_shortcuts::{MouseBinding, MouseChord};

/// Current version of `editor_keymap.ron`.
pub const EDITOR_KEYMAP_FORMAT_VERSION: u32 = 2;

/// Editor keys that are not palette commands but are always handled: Ctrl+Y redoes beside
/// Ctrl+Shift+Z and Ctrl+Shift+P opens the palette. User shortcuts run before the panels draw, so a
/// user chord equal to one of these takes it away; [`conflicts`] lists that. The viewport's fly keys
/// and the outliner's keys are commands with built-in shortcuts since ADR-2696, so binding one moves
/// it and [`conflicts`] lists them as any other built-in shortcut.
pub const FIXED_EDITOR_KEYS: &[(&str, &str)] = &[
    ("Ctrl+Y", "edit.redo (second key)"),
    ("Ctrl+Shift+P", "the command palette"),
];

/// Version 2 of the file. Version 1 is the same without `mouse`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct KeymapFileV2 {
    #[serde(default = "crate::editor_prefs::version_missing")]
    format_version: u32,
    #[serde(default)]
    bindings: BTreeMap<String, String>,
    #[serde(default)]
    mouse: BTreeMap<String, String>,
}

/// File entries of command ids this build does not know, written back unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnknownBindings {
    /// Entries of the `bindings` table.
    pub keys: BTreeMap<String, String>,
    /// Entries of the `mouse` table.
    pub mouse: BTreeMap<String, String>,
}

impl UnknownBindings {
    /// How many entries there are.
    #[must_use]
    pub fn len(&self) -> usize {
        self.keys.len() + self.mouse.len()
    }

    /// Whether there are none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.mouse.is_empty()
    }

    /// The file keys, each once, sorted.
    #[must_use]
    pub fn ids(&self) -> std::collections::BTreeSet<&str> {
        self.keys
            .keys()
            .chain(self.mouse.keys())
            .map(String::as_str)
            .collect()
    }
}

/// Why a keymap file was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeymapError {
    /// Not a keymap file.
    Parse(String),
    /// Written by a newer editor.
    Newer {
        /// The file's version.
        found: u32,
    },
    /// Reading or writing failed.
    Io(String),
}

impl KeymapError {
    /// The agent error code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Parse(_) => "keymap_parse",
            Self::Newer { .. } => "keymap_newer",
            Self::Io(_) => "keymap_io",
        }
    }
}

impl std::fmt::Display for KeymapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Parse(m) | Self::Io(m) => f.write_str(m),
            Self::Newer { found } => write!(
                f,
                "written by a newer editor (format_version {found}, this editor reads up to {EDITOR_KEYMAP_FORMAT_VERSION}); left untouched"
            ),
        }
    }
}

impl std::error::Error for KeymapError {}

/// One entry a read dropped or set aside.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeymapProblem {
    /// No command has the id (the binding is kept for write-back, not applied).
    UnknownCommand {
        /// The id.
        id: String,
    },
    /// The chord does not parse.
    BadChord {
        /// The command.
        id: String,
        /// The text.
        keys: String,
    },
    /// The mouse shortcut does not parse.
    BadMouse {
        /// The command.
        id: String,
        /// The text.
        button: String,
    },
    /// A mouse shortcut for a command whose shortcut is held, not pressed.
    HeldCommand {
        /// The command.
        id: String,
    },
    /// The chord is Ctrl+Shift+P.
    Reserved {
        /// The command.
        id: String,
    },
    /// A safety key bound in a non-global scope (refused: safety keys are global).
    SafetyKey {
        /// The command.
        id: String,
        /// The chord.
        keys: String,
    },
    /// Two commands claim one chord; the first (in id order) keeps it.
    Duplicate {
        /// The chord.
        keys: String,
        /// The command that kept it.
        kept: String,
        /// The command that lost it.
        dropped: String,
    },
}

impl KeymapProblem {
    /// One line for people and agents.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::UnknownCommand { id } => format!("{id}: no such command in this editor; kept in the file"),
            Self::BadChord { id, keys } => format!("{id}: {keys:?} is not a key chord; dropped"),
            Self::BadMouse { id, button } => format!("{id}: {button:?} is not a mouse shortcut; dropped"),
            Self::HeldCommand { id } => {
                format!("{id}: works while its key is held and takes no mouse shortcut; dropped")
            }
            Self::Reserved { id } => format!("{id}: Ctrl+Shift+P opens the palette; dropped"),
            Self::SafetyKey { id, keys } => {
                format!("{id}: {keys} is a safety key and stays global; dropped")
            }
            Self::Duplicate { keys, kept, dropped } => {
                format!("{keys}: bound to both {kept} and {dropped}; {kept} keeps it")
            }
        }
    }

    /// The problem's wire kind.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::UnknownCommand { .. } => "unknown_command",
            Self::BadChord { .. } => "bad_chord",
            Self::BadMouse { .. } => "bad_mouse",
            Self::HeldCommand { .. } => "held_command",
            Self::Reserved { .. } => "reserved",
            Self::SafetyKey { .. } => "safety_key",
            Self::Duplicate { .. } => "duplicate",
        }
    }
}

/// A read keymap file.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct KeymapRead {
    /// The bindings that apply.
    pub keymap: CommandKeymap,
    /// Bindings of unknown command ids, kept for write-back.
    pub unknown: UnknownBindings,
    /// What was dropped or set aside.
    pub problems: Vec<KeymapProblem>,
}

/// The `from` versions of the registered `editor_keymap.ron` migration steps. 1 → 2: the `mouse`
/// table is new and a file without it has no mouse shortcuts, so a version 1 file reads as it is.
#[must_use]
pub fn keymap_migration_sources() -> Vec<u32> {
    vec![1]
}

/// The serde shape of `editor_keymap.ron` (ADR-7902: the `editor-keymap` format).
#[must_use]
pub fn keymap_schema_fingerprint() -> String {
    regia_core::schema::join_field_lists(&[regia_core::schema::serde_field_names::<KeymapFileV2>()])
}

/// Reads keymap text of any supported version.
///
/// # Errors
///
/// [`KeymapError::Parse`] or [`KeymapError::Newer`].
pub fn parse_keymap(text: &str) -> Result<KeymapRead, KeymapError> {
    let file = crate::editor_prefs::read_versioned(text, EDITOR_KEYMAP_FORMAT_VERSION, |f: &KeymapFileV2| {
        f.format_version
    })
    .map_err(|e| match e {
        crate::editor_prefs::VersionedError::Parse(m) => KeymapError::Parse(m),
        crate::editor_prefs::VersionedError::Newer(found) => KeymapError::Newer { found },
    })?;
    let mut read = KeymapRead::default();
    for (key, keys) in file.bindings {
        let Some((scope, id)) = split_scoped_key(&key) else {
            read.problems
                .push(KeymapProblem::UnknownCommand { id: key.clone() });
            read.unknown.keys.insert(key, keys);
            continue;
        };
        let Some(def) = find(id) else {
            read.problems
                .push(KeymapProblem::UnknownCommand { id: key.clone() });
            read.unknown.keys.insert(key, keys);
            continue;
        };
        let Some(chord) = KeyChord::parse(&keys) else {
            read.problems.push(KeymapProblem::BadChord { id: key, keys });
            continue;
        };
        if read.keymap.bindings.contains_key(def.id) {
            // One binding per command: the second scope's entry is kept for write-back, not applied.
            read.problems.push(KeymapProblem::Duplicate {
                keys: chord.label(),
                kept: def.id.to_owned(),
                dropped: key.clone(),
            });
            read.unknown.keys.insert(key, keys);
            continue;
        }
        if let Some((kept, _)) = read
            .keymap
            .bindings
            .iter()
            .find(|(other, c)| **c == chord && read.keymap.scope_of(other) == scope)
        {
            read.problems.push(KeymapProblem::Duplicate {
                keys: chord.label(),
                kept: (*kept).to_owned(),
                dropped: key,
            });
            continue;
        }
        match read.keymap.bind_in(def.id, chord, scope) {
            Ok(_) => {}
            Err(BindError::Reserved) => read.problems.push(KeymapProblem::Reserved { id: key }),
            Err(BindError::UnknownCommand) => read.problems.push(KeymapProblem::UnknownCommand { id: key }),
            Err(BindError::HeldCommand) => read.problems.push(KeymapProblem::HeldCommand { id: key }),
            Err(BindError::SafetyKey) => read.problems.push(KeymapProblem::SafetyKey {
                id: key,
                keys: chord.label(),
            }),
        }
    }
    read_mouse(file.mouse, &mut read);
    Ok(read)
}

/// Reads the file's `mouse` table into `read`, by the rules of the `bindings` table.
fn read_mouse(entries: BTreeMap<String, String>, read: &mut KeymapRead) {
    for (key, text) in entries {
        let known = split_scoped_key(&key).and_then(|(scope, id)| Some((scope, find(id)?)));
        let Some((scope, def)) = known else {
            read.problems
                .push(KeymapProblem::UnknownCommand { id: key.clone() });
            read.unknown.mouse.insert(key, text);
            continue;
        };
        let Some(chord) = MouseChord::parse(&text) else {
            read.problems.push(KeymapProblem::BadMouse {
                id: key,
                button: text,
            });
            continue;
        };
        if read.keymap.mouse.contains_key(def.id) {
            // One mouse shortcut per command: the second scope's entry is kept for write-back.
            read.problems.push(KeymapProblem::Duplicate {
                keys: chord.label(),
                kept: def.id.to_owned(),
                dropped: key.clone(),
            });
            read.unknown.mouse.insert(key, text);
            continue;
        }
        let binding = MouseBinding { chord, scope };
        if let Some((kept, _)) = read.keymap.mouse.iter().find(|(_, held)| **held == binding) {
            read.problems.push(KeymapProblem::Duplicate {
                keys: chord.label(),
                kept: (*kept).to_owned(),
                dropped: key,
            });
            continue;
        }
        // The id is known, so the only refusal left is a held command.
        if read.keymap.bind_mouse(def.id, chord, scope).is_err() {
            read.problems.push(KeymapProblem::HeldCommand { id: key });
        }
    }
}

/// Splits a file key into its scope and command id: `"viewport:view.toggle_grid"` is the viewport
/// scope, a key without a `:` is global. `None` for an unknown scope name.
#[must_use]
pub fn split_scoped_key(key: &str) -> Option<(ShortcutScope, &str)> {
    match key.split_once(':') {
        None => Some((ShortcutScope::Global, key)),
        Some((scope, id)) => {
            let scope = ShortcutScope::parse(scope)?;
            (scope != ShortcutScope::Global).then_some((scope, id))
        }
    }
}

/// The file key of a binding of `id` in `scope` (the inverse of [`split_scoped_key`]).
#[must_use]
pub fn scoped_key(scope: ShortcutScope, id: &str) -> String {
    if scope == ShortcutScope::Global {
        id.to_owned()
    } else {
        format!("{}:{id}", scope.name())
    }
}

/// The file text of `keymap` (plus kept unknown bindings), current version, ids sorted.
#[must_use]
pub fn keymap_to_text(keymap: &CommandKeymap, unknown: &UnknownBindings) -> String {
    let UnknownBindings { mut keys, mut mouse } = unknown.clone();
    for (id, chord) in &keymap.bindings {
        keys.insert(scoped_key(keymap.scope_of(id), id), chord.label());
    }
    for (id, binding) in &keymap.mouse {
        mouse.insert(scoped_key(binding.scope, id), binding.chord.label());
    }
    let file = KeymapFileV2 {
        format_version: EDITOR_KEYMAP_FORMAT_VERSION,
        bindings: keys,
        mouse,
    };
    ron::ser::to_string_pretty(&file, regia_core::ron_pretty())
        .unwrap_or_else(|_| format!("(format_version: {EDITOR_KEYMAP_FORMAT_VERSION}, bindings: {{}})"))
}

/// A user chord that collides with something else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyConflict {
    /// The chord.
    pub keys: String,
    /// The command the user bound it to.
    pub command: &'static str,
    /// What else uses it: another command's built-in shortcut, a global user binding, or a fixed
    /// editor key.
    pub shadows: String,
    /// The scope of the user binding.
    pub scope: ShortcutScope,
}

/// Whether bindings in scopes `a` and `b` can collide: in the same scope, or when either is global.
#[must_use]
pub fn scopes_clash(a: ShortcutScope, b: ShortcutScope) -> bool {
    a == b || a == ShortcutScope::Global || b == ShortcutScope::Global
}

/// Every user chord or mouse shortcut that shadows another command's built-in shortcut, a global
/// user binding (for a scoped one), a fixed editor key, or a standard OS application shortcut
/// (macOS Cmd+Q/W/,/H/M). The user binding wins while it exists (a scoped one while its panel has
/// focus), except for macOS app shortcuts which take precedence; the list tells the user what
/// clashes. Bindings in two different non-global scopes never conflict.
#[must_use]
pub fn conflicts(keymap: &CommandKeymap) -> Vec<KeyConflict> {
    conflicts_for_os(keymap, crate::os_input::KeyOs::host())
}

/// [`conflicts`] evaluated for `os` so macOS app-chord conflict warnings are tested on every host
/// (ADR-13682).
#[must_use]
pub fn conflicts_for_os(keymap: &CommandKeymap, os: crate::os_input::KeyOs) -> Vec<KeyConflict> {
    let mut out = Vec::new();
    for (&id, chord) in &keymap.bindings {
        let scope = keymap.scope_of(id);
        for def in COMMANDS.iter() {
            if def.id == id || def.shortcut.is_empty() {
                continue;
            }
            // A command's built-in shortcut is shadowed only while the user has not moved it.
            if keymap.bindings.contains_key(def.id) {
                continue;
            }
            if KeyChord::parse(def.shortcut) == Some(*chord) && scopes_clash(scope, builtin_scope(def.id)) {
                out.push(KeyConflict {
                    keys: chord.label(),
                    command: id,
                    shadows: format!("{} (built-in shortcut of {})", def.title, def.id),
                    scope,
                });
            }
        }
        // A scoped binding shadows a global user binding of the same chord while its panel has focus.
        if scope != ShortcutScope::Global {
            for (&other, other_chord) in &keymap.bindings {
                if other != id && other_chord == chord && keymap.scope_of(other) == ShortcutScope::Global {
                    out.push(KeyConflict {
                        keys: chord.label(),
                        command: id,
                        shadows: format!("{other} (global) while the {} has focus", scope.label()),
                        scope,
                    });
                }
            }
        }
        for (keys, what) in FIXED_EDITOR_KEYS {
            if KeyChord::parse(keys) == Some(*chord) {
                out.push(KeyConflict {
                    keys: chord.label(),
                    command: id,
                    shadows: (*what).to_owned(),
                    scope,
                });
            }
        }
        if let Some(action) = crate::os_input::app_action_for(*chord, os) {
            out.push(KeyConflict {
                keys: chord.label(),
                command: id,
                shadows: action.mac_conflict_label().to_owned(),
                scope,
            });
        }
    }
    for (&id, binding) in &keymap.mouse {
        out.extend(
            crate::mouse_shortcuts::shadows(&keymap.mouse, id, binding)
                .into_iter()
                .map(|shadows| KeyConflict {
                    keys: binding.chord.label(),
                    command: id,
                    shadows,
                    scope: binding.scope,
                }),
        );
    }
    out
}

/// How an import combines with the current keymap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportMode {
    /// Imported bindings are added; a chord moves to the imported command.
    Merge,
    /// The imported keymap replaces the current one.
    Replace,
}

impl ImportMode {
    /// Parses `merge` or `replace`.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "merge" => Some(Self::Merge),
            "replace" => Some(Self::Replace),
            _ => None,
        }
    }
}

/// What an import did (or would do, for a dry run).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ImportReport {
    /// The keymap after the import.
    pub keymap: CommandKeymap,
    /// Bindings the import set, by command id.
    pub applied: Vec<(&'static str, String)>,
    /// Commands that lost their chord to an imported binding.
    pub moved_from: Vec<&'static str>,
    /// What the file reader dropped or set aside.
    pub problems: Vec<KeymapProblem>,
    /// Conflicts in the resulting keymap.
    pub conflicts: Vec<KeyConflict>,
}

/// Combines `current` with the keymap in `text`.
///
/// # Errors
///
/// The text is not a keymap file this editor reads.
pub fn import_keymap(
    current: &CommandKeymap,
    text: &str,
    mode: ImportMode,
) -> Result<ImportReport, KeymapError> {
    let read = parse_keymap(text)?;
    let mut keymap = match mode {
        ImportMode::Merge => current.clone(),
        ImportMode::Replace => CommandKeymap::default(),
    };
    keymap.recording = None;
    keymap.recording_mouse = None;
    let mut report = ImportReport {
        problems: read.problems,
        ..Default::default()
    };
    for (&id, &chord) in &read.keymap.bindings {
        if let Ok(Some(from)) = keymap.bind_in(id, chord, read.keymap.scope_of(id)) {
            report.moved_from.push(from);
        }
        report.applied.push((id, chord.label()));
    }
    for (&id, binding) in &read.keymap.mouse {
        if let Ok(Some(from)) = keymap.bind_mouse(id, binding.chord, binding.scope) {
            report.moved_from.push(from);
        }
        report.applied.push((id, binding.chord.label()));
    }
    report.conflicts = conflicts(&keymap);
    report.keymap = keymap;
    Ok(report)
}

/// The persistence state of the keymap file.
#[derive(Resource, Debug, Clone, Default, PartialEq)]
pub struct KeymapStore {
    /// Whether the file was read this session.
    pub loaded: bool,
    /// The bindings last written (or read).
    pub saved: BTreeMap<&'static str, KeyChord>,
    /// The scopes last written (or read), with [`Self::saved`].
    pub saved_scopes: BTreeMap<&'static str, ShortcutScope>,
    /// The mouse shortcuts last written (or read), with [`Self::saved`].
    pub saved_mouse: BTreeMap<&'static str, MouseBinding>,
    /// The preset applied (or saved) last (`None` before any). Read it through
    /// [`Self::active_preset_for`]: an edit after the preset makes the keymap custom again.
    pub active_preset: Option<String>,
    /// The bindings and scopes [`Self::active_preset`] set, to tell a later edit apart.
    pub preset_keymap: Option<PresetKeymap>,
    /// Bindings of command ids this build does not know, written back unchanged.
    pub unknown: UnknownBindings,
    /// Set when the file must not be written (a newer editor wrote it); the reason.
    pub read_only: Option<String>,
    /// What the last read reported.
    pub problems: Vec<String>,
    /// The last write error, if any.
    pub last_error: Option<String>,
}

/// The bindings and scopes a preset left in [`CommandKeymap`] when it was applied or saved.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PresetKeymap {
    /// Command id → chord, as [`CommandKeymap::bindings`].
    pub bindings: BTreeMap<&'static str, KeyChord>,
    /// The non-global scopes, as [`CommandKeymap::scopes`].
    pub scopes: BTreeMap<&'static str, ShortcutScope>,
    /// The mouse shortcuts, as [`CommandKeymap::mouse`].
    pub mouse: BTreeMap<&'static str, MouseBinding>,
}

impl PresetKeymap {
    fn of(keymap: &CommandKeymap) -> Self {
        Self {
            bindings: keymap.bindings.clone(),
            scopes: keymap.scopes.clone(),
            mouse: keymap.mouse.clone(),
        }
    }
}

impl KeymapStore {
    /// Whether the shortcuts of `keymap` are the ones last written or read.
    #[must_use]
    pub fn holds(&self, keymap: &CommandKeymap) -> bool {
        self.saved == keymap.bindings
            && self.saved_scopes == keymap.scopes
            && self.saved_mouse == keymap.mouse
    }

    /// Takes the shortcuts of `keymap` as the ones in the file.
    fn note_saved(&mut self, keymap: &CommandKeymap) {
        self.saved = keymap.bindings.clone();
        self.saved_scopes = keymap.scopes.clone();
        self.saved_mouse = keymap.mouse.clone();
    }

    /// The active preset's name while `keymap` still holds what the preset set; `None` (custom)
    /// once a rebind, reset or import changed it, whichever path made the change.
    #[must_use]
    pub fn active_preset_for(&self, keymap: &CommandKeymap) -> Option<&str> {
        let name = self.active_preset.as_deref()?;
        match &self.preset_keymap {
            Some(set) if *set == PresetKeymap::of(keymap) => Some(name),
            Some(_) => None,
            // A name set without a snapshot (a host that fills the field itself) is taken as is.
            None => Some(name),
        }
    }

    /// [`Self::active_preset_for`] against the world's [`CommandKeymap`] (empty when absent).
    #[must_use]
    pub fn active_preset_in(world: &World) -> Option<String> {
        let store = world.get_resource::<Self>()?;
        let empty = CommandKeymap::default();
        let keymap = world.get_resource::<CommandKeymap>().unwrap_or(&empty);
        store.active_preset_for(keymap).map(str::to_owned)
    }
}

/// Reads the keymap file named by [`EditorConfigPaths`] into [`CommandKeymap`] (once per session).
/// Shortcuts bound in this session before the read win over the file's and are saved.
pub fn load_keymap(world: &mut World) {
    if world.get_resource::<KeymapStore>().is_some_and(|s| s.loaded) {
        return;
    }
    let path = world
        .get_resource::<EditorConfigPaths>()
        .and_then(EditorConfigPaths::keymap_file);
    let mut store = KeymapStore {
        loaded: true,
        read_only: world
            .get_resource::<EditorConfigPaths>()
            .and_then(EditorConfigPaths::refused_text),
        ..Default::default()
    };
    let session = world.get_resource::<CommandKeymap>().cloned().unwrap_or_default();
    let mut keymap = session.clone();
    if let Some(path) = path {
        match read_keymap_file(&path) {
            Ok(Some(read)) => {
                keymap = read.keymap;
                keymap.recording = session.recording;
                keymap.recording_mouse = session.recording_mouse;
                store.unknown = read.unknown;
                store.problems = read.problems.iter().map(KeymapProblem::message).collect();
            }
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(target: "regia_editor", "{}: {err}", path.display());
                if matches!(err, KeymapError::Newer { .. }) {
                    store.read_only = Some(err.to_string());
                } else {
                    // A file that does not parse or cannot be read is never replaced: the next
                    // shortcut edit would lose every binding in it.
                    store.problems.push(format!(
                        "{}: {err}; using no user shortcuts, and the file is left untouched until it is fixed",
                        path.display()
                    ));
                    store.read_only = Some(format!("{}: {err}; left untouched", path.display()));
                }
            }
        }
    }
    // Saved = the file's bindings, so session bindings layered on top below are written.
    store.note_saved(&keymap);
    for (&id, &chord) in &session.bindings {
        let _ = keymap.bind_in(id, chord, session.scope_of(id));
    }
    for (&id, binding) in &session.mouse {
        let _ = keymap.bind_mouse(id, binding.chord, binding.scope);
    }
    world.insert_resource(keymap);
    world.insert_resource(store);
}

/// Reads a keymap file; `Ok(None)` when it does not exist.
///
/// # Errors
///
/// The file cannot be read, does not parse, or is from a newer editor.
pub fn read_keymap_file(path: &Path) -> Result<Option<KeymapRead>, KeymapError> {
    match regia_core::regular_file::read_to_string(path) {
        Ok(text) => parse_keymap(&text).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(KeymapError::Io(format!("cannot read {}: {e}", path.display()))),
    }
}

/// Writes the keymap when its bindings changed since the last write (and the file is writable).
/// Returns whether it wrote.
pub fn persist_keymap(world: &mut World) -> bool {
    let Some(path) = world
        .get_resource::<EditorConfigPaths>()
        .and_then(EditorConfigPaths::keymap_file)
    else {
        return false;
    };
    let Some(keymap) = world.get_resource::<CommandKeymap>() else {
        return false;
    };
    let Some(store) = world.get_resource::<KeymapStore>() else {
        return false;
    };
    if store.holds(keymap) || store.read_only.is_some() {
        return false;
    }
    let text = keymap_to_text(keymap, &store.unknown);
    let result = crate::level_io::write_atomic(&path, text.as_bytes());
    let mut store = store.clone();
    // A failed write is not retried every frame: the next change tries again.
    store.note_saved(keymap);
    store.last_error = result.as_ref().err().cloned();
    if let Err(err) = &result {
        tracing::warn!(target: "regia_editor", "keymap not saved: {err}");
    }
    world.insert_resource(store);
    result.is_ok()
}

// ---------------------------------------------------------------------------------------------
// Scopes (ADR-7767)

/// Where a user shortcut applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum ShortcutScope {
    /// Everywhere (the default, and every binding written before scopes existed).
    #[default]
    Global,
    /// The 3D viewport has focus.
    Viewport,
    /// The Outliner has focus.
    Outliner,
    /// The Inspector has focus.
    Inspector,
    /// The Content Browser has focus.
    Content,
    /// A graph canvas has focus (material, animation, procedural, behavior, state tree,
    /// conversation, VFX, logic).
    Graph,
    /// A timeline has focus (sequence curves, shots, clips, montages, UI animation).
    Timeline,
    /// A text field has the keyboard (only text-scope bindings run while typing).
    Text,
}

impl ShortcutScope {
    /// Every scope, in the Keymap tab's order.
    pub const ALL: [Self; 8] = [
        Self::Global,
        Self::Viewport,
        Self::Outliner,
        Self::Inspector,
        Self::Content,
        Self::Graph,
        Self::Timeline,
        Self::Text,
    ];

    /// The wire and file name (`global`, `viewport`, `outliner`, `inspector`, `content`, `graph`,
    /// `timeline`, `text`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Viewport => "viewport",
            Self::Outliner => "outliner",
            Self::Inspector => "inspector",
            Self::Content => "content",
            Self::Graph => "graph",
            Self::Timeline => "timeline",
            Self::Text => "text",
        }
    }

    /// The name shown in the Keymap tab.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Global => "Global",
            Self::Viewport => "Viewport",
            Self::Outliner => "Outliner",
            Self::Inspector => "Inspector",
            Self::Content => "Content Browser",
            Self::Graph => "Graph canvas",
            Self::Timeline => "Timeline",
            Self::Text => "Text field",
        }
    }

    /// Parses [`Self::name`].
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.name() == name)
    }

    /// The scope a focused panel gives its shortcuts (global for panels without their own).
    #[must_use]
    pub fn of_panel(panel: crate::shell::Panel) -> Self {
        use crate::shell::Panel as P;
        match panel {
            P::Viewport => Self::Viewport,
            P::Outliner => Self::Outliner,
            P::Inspector => Self::Inspector,
            P::Content => Self::Content,
            P::MaterialGraph
            | P::AnimGraph
            | P::ProcGraph
            | P::BehaviorTree
            | P::StateTreeEditor
            | P::Conversation
            | P::VfxEditor
            | P::LogicGraph => Self::Graph,
            P::SeqCurves | P::Shots | P::AnimClip | P::Montage | P::UiAnim => Self::Timeline,
            _ => Self::Global,
        }
    }
}

/// The safety keys: always global, never bound in a scope (`shortcut_safety_key`), so no focused
/// panel can take stop-play, save, undo or redo away.
pub const SAFETY_KEYS: &[(&str, &str)] = &[
    ("Escape", "stop play"),
    ("Ctrl+S", "save"),
    ("Ctrl+Z", "undo"),
    ("Ctrl+Shift+Z", "redo"),
    ("Ctrl+Y", "redo (second key)"),
];

/// Whether `chord` is one of [`SAFETY_KEYS`].
#[must_use]
pub fn is_safety_key(chord: KeyChord) -> bool {
    SAFETY_KEYS
        .iter()
        .any(|(keys, _)| KeyChord::parse(keys) == Some(chord))
}

/// The scope of a command's built-in shortcut: the viewport's keys (camera, gizmo, framing,
/// placement, collider handles, the 2D mode's layer keys) and the outliner's keys act only in their panel; the Logic
/// Graph's F9 (`logic.*`) acts only in a graph panel.
#[must_use]
pub fn builtin_scope(id: &str) -> ShortcutScope {
    if id.starts_with("camera.")
        || id.starts_with("gizmo.")
        || id.starts_with("mode2d.")
        || matches!(
            id,
            "view.frame_selection" | "selection.drop_to_floor" | "collider.toggle_handles"
        )
    {
        ShortcutScope::Viewport
    } else if id.starts_with("outliner.") {
        ShortcutScope::Outliner
    } else if id.starts_with("logic.") {
        // The Logic Graph's F9 (ADR-10217 (2)).
        ShortcutScope::Graph
    } else {
        ShortcutScope::Global
    }
}

/// Commands whose built-in shortcut the palette's dispatcher runs itself (the other built-in
/// shortcuts are read by their panel). F1 (`help.context`) works in every scope, typing included.
pub const DISPATCHED_BUILTINS: &[&str] = &["help.context"];

/// Whether the dispatcher or the held-key test matches command `id`'s built-in shortcut, so that
/// [`PHYSICAL_KEYS_PREF`] applies to it; a panel reads the other built-in shortcuts itself.
pub(crate) fn is_dispatched(id: &str) -> bool {
    DISPATCHED_BUILTINS.contains(&id)
        || HOLD_COMMANDS.contains(&id)
        || crate::command_palette::GLOBAL_SHORTCUT_COMMANDS.contains(&id)
}

/// The panel whose tab had keyboard focus in the last drawn frame; the shell writes it, the
/// dispatcher reads it to pick the scope.
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FocusedPanel(pub Option<crate::shell::Panel>);

/// The scope the dispatcher uses now: text while a text field has the keyboard, else the focused
/// panel's.
#[must_use]
pub fn active_scope(world: &World, text_focused: bool) -> ShortcutScope {
    if text_focused {
        return ShortcutScope::Text;
    }
    world
        .get_resource::<FocusedPanel>()
        .and_then(|f| f.0)
        .map_or(ShortcutScope::Global, ShortcutScope::of_panel)
}

fn modifier_count(chord: KeyChord) -> u8 {
    u8::from(chord.command) + u8::from(chord.shift) + u8::from(chord.alt)
}

/// The bindings the dispatcher tries, in order, while `active` is the scope: a chord with more
/// modifiers first (so Ctrl+Shift+K is not taken by Ctrl+K, nor global Shift+X by a scoped X), and
/// among equal ones the user bindings of `active` (unless it is global), then the global user
/// bindings (not while typing), then the [`DISPATCHED_BUILTINS`] the user did not move. Held
/// commands are never dispatched.
#[must_use]
pub fn dispatch_order(keymap: &CommandKeymap, active: ShortcutScope) -> Vec<(&'static str, KeyChord)> {
    let mut scoped = Vec::new();
    let mut global = Vec::new();
    for (&id, &chord) in &keymap.bindings {
        if HOLD_COMMANDS.contains(&id) {
            continue;
        }
        let scope = keymap.scope_of(id);
        if scope == ShortcutScope::Global {
            if active != ShortcutScope::Text {
                global.push((id, chord));
            }
        } else if scope == active {
            scoped.push((id, chord));
        }
    }
    for id in DISPATCHED_BUILTINS {
        if keymap.bindings.contains_key(id) {
            continue;
        }
        if let Some(def) = find(id)
            && let Some(chord) = KeyChord::parse(def.shortcut)
        {
            global.push((def.id, chord));
        }
    }
    // egui matches a chord without Shift or Alt also when they are held, so the chords with more
    // modifiers go first across both groups; on a tie the focused scope's binding wins (stable sort).
    scoped.extend(global);
    scoped.sort_by_key(|(_, c)| std::cmp::Reverse(modifier_count(*c)));
    scoped
}

/// The command a press of `chord` runs while `active` is the scope ([`dispatch_order`]'s first
/// exact match).
#[must_use]
pub fn resolve(keymap: &CommandKeymap, active: ShortcutScope, chord: KeyChord) -> Option<&'static str> {
    dispatch_order(keymap, active)
        .into_iter()
        .find(|(_, c)| *c == chord)
        .map(|(id, _)| id)
}

/// A key chord the Keymap tab's "Press a key…" search is waiting for. The palette's key handler
/// takes the next press (before any shortcut runs) and stores it in `captured`; Escape cancels.
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChordCapture {
    /// Whether the next press is captured.
    pub active: bool,
    /// The chord captured last.
    pub captured: Option<KeyChord>,
    /// The egui frame the Keymap tab last drew the pending capture in; a capture whose tab is no
    /// longer drawn (another tab, the window closed) is dropped instead of eating a later key.
    pub armed_frame: u64,
}

// ---------------------------------------------------------------------------------------------
// Shortcuts by key position (ADR-13317)

/// The preference that records and matches shortcuts by key position instead of by the letter the
/// keyboard layout prints on the key (`false` by default).
///
/// With it on, a key press stands for the key at the same position on a US layout (egui's
/// `physical_key`, filled by the windowing backend from the scan code), so a binding recorded on
/// one layout fires on the same keys on another; the stored chord names that US-position key, so
/// the keymap file keeps its shape. The primary modifier needs no setting: [`KeyChord::command`]
/// is egui's `Modifiers::command`, Ctrl on Linux and Windows and Cmd on macOS, and the file spells
/// it `Ctrl` on every OS.
pub const PHYSICAL_KEYS_PREF: &str = "keymap.physical_keys";

/// Whether the editor matches shortcuts by key position ([`PHYSICAL_KEYS_PREF`]).
#[must_use]
pub fn physical_keys(world: &World) -> bool {
    world
        .get_resource::<crate::editor_prefs::EditorPreferences>()
        .is_some_and(|prefs| prefs.bool(PHYSICAL_KEYS_PREF))
}

/// The key a press stands for: the key at its position when `physical` and the backend reported
/// one, else the key the layout produced.
#[must_use]
pub fn press_key(key: egui::Key, physical_key: Option<egui::Key>, physical: bool) -> egui::Key {
    if physical {
        physical_key.unwrap_or(key)
    } else {
        key
    }
}

/// The chord a key press records in the shortcut editor ([`press_key`] with its modifiers).
#[must_use]
pub fn recorded_chord(
    key: egui::Key,
    physical_key: Option<egui::Key>,
    modifiers: egui::Modifiers,
    physical: bool,
) -> KeyChord {
    crate::command_palette::chord_of(press_key(key, physical_key, physical), modifiers)
}

/// Whether a key press fires `chord`: the same key ([`press_key`]), the primary modifier exactly as
/// the chord has it, and the chord's Shift and Alt held (an extra Shift or Alt is allowed, as
/// egui's own shortcut match allows it, so `Ctrl+Plus` fires with the Shift a layout needs).
#[must_use]
pub fn press_fires(
    chord: KeyChord,
    key: egui::Key,
    physical_key: Option<egui::Key>,
    modifiers: egui::Modifiers,
    physical: bool,
) -> bool {
    press_key(key, physical_key, physical) == chord.key
        && modifiers.matches_logically(chord.shortcut().modifiers)
}

#[derive(Clone, Default)]
struct PhysicalHeldKeys {
    frame: Option<u64>,
    keys: BTreeMap<egui::Key, egui::Key>,
}

fn held_keys_id(ctx: &egui::Context) -> egui::Id {
    egui::Id::new(("regia_editor::physical_held_keys", ctx.viewport_id()))
}

/// Records physical positions before shortcut handlers consume the frame's key events.
pub(crate) fn observe_physical_keys(ctx: &egui::Context) {
    let _span = tracing::trace_span!("editor.physical_keys").entered();
    let id = held_keys_id(ctx);
    let frame = ctx.cumulative_frame_nr();
    let mut held = ctx
        .data(|data| data.get_temp::<PhysicalHeldKeys>(id))
        .unwrap_or_default();
    if held.frame == Some(frame) {
        return;
    }
    ctx.input(|input| {
        if !input.focused {
            held.keys.clear();
            return;
        }
        for event in &input.events {
            if let egui::Event::Key {
                key,
                physical_key,
                pressed,
                ..
            } = event
            {
                if *pressed {
                    held.keys.insert(physical_key.unwrap_or(*key), *key);
                } else if let Some(position) = physical_key {
                    held.keys.remove(position);
                } else {
                    held.keys.retain(|_, logical| *logical != *key);
                }
            }
        }
        held.keys.retain(|_, logical| input.key_down(*logical));
    });
    held.frame = Some(frame);
    ctx.data_mut(|data| data.insert_temp(id, held));
}

/// Whether a command chord is held, by physical position when `physical` is enabled.
///
/// Positions persist across frames without repeat events, clear on release or focus loss, and
/// are isolated per egui viewport. A backend without physical positions uses logical keys.
/// Modifiers follow [`crate::command_palette::chord_held`], including extra Shift while flying.
#[must_use]
pub fn chord_held(ctx: &egui::Context, chord: KeyChord, physical: bool) -> bool {
    if !physical {
        return ctx.input(|input| crate::command_palette::chord_held(input, chord));
    }
    observe_physical_keys(ctx);
    let id = held_keys_id(ctx);
    let logical = ctx
        .data(|data| data.get_temp::<PhysicalHeldKeys>(id))
        .and_then(|held| held.keys.get(&chord.key).copied());
    logical.is_some_and(|key| {
        ctx.input(|input| crate::command_palette::chord_held(input, KeyChord { key, ..chord }))
    })
}

/// Takes the first key press of the frame for the shortcut editor: `(key, physical_key,
/// modifiers)`. The text events after the press are dropped too, so the press's character never
/// lands in a focused text field.
pub fn take_key_press(
    input: &mut egui::InputState,
) -> Option<(egui::Key, Option<egui::Key>, egui::Modifiers)> {
    let mut found = None;
    input.events.retain(|e| match e {
        egui::Event::Key {
            key,
            physical_key,
            pressed: true,
            modifiers,
            ..
        } if found.is_none() => {
            found = Some((*key, *physical_key, *modifiers));
            false
        }
        // The chord's character must not land in a text field.
        egui::Event::Text(_) => found.is_none(),
        _ => true,
    });
    found
}

/// Consumes every key press of the frame that fires `chord` ([`press_fires`]) and returns whether
/// one did. With `physical` off this is egui's own `consume_shortcut`.
pub fn consume_chord(input: &mut egui::InputState, chord: KeyChord, physical: bool) -> bool {
    if !physical {
        return input.consume_shortcut(&chord.shortcut());
    }
    let mut hit = false;
    input.events.retain(|e| {
        let fires = matches!(
            e,
            egui::Event::Key { key, physical_key, pressed: true, modifiers, .. }
                if press_fires(chord, *key, *physical_key, *modifiers, true)
        );
        hit |= fires;
        !fires
    });
    hit
}

// ---------------------------------------------------------------------------------------------
// Lookup and the keyboard map

/// One command a chord runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChordUse {
    /// The command id.
    pub id: &'static str,
    /// The command title.
    pub title: &'static str,
    /// Where the chord runs it.
    pub scope: ShortcutScope,
    /// Whether it is a user binding (else the built-in shortcut).
    pub user: bool,
}

/// What a chord does.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChordLookup {
    /// The chord's label.
    pub keys: String,
    /// Every command it runs, in any scope.
    pub uses: Vec<ChordUse>,
    /// Fixed editor keys and safety keys on the chord.
    pub fixed: Vec<&'static str>,
    /// Whether two of its uses collide (same scope, or one global).
    pub conflict: bool,
}

/// Every command `chord` runs in any scope (user bindings, and built-in shortcuts the user did not
/// move), plus the fixed, safety and OS application keys on it.
#[must_use]
pub fn lookup(keymap: &CommandKeymap, chord: KeyChord) -> ChordLookup {
    lookup_for_os(keymap, chord, crate::os_input::KeyOs::host())
}

/// [`lookup`] evaluated for `os` (ADR-13682).
#[must_use]
pub fn lookup_for_os(keymap: &CommandKeymap, chord: KeyChord, os: crate::os_input::KeyOs) -> ChordLookup {
    let mut out = ChordLookup {
        keys: chord.label(),
        ..Default::default()
    };
    for def in COMMANDS.iter() {
        let (effective, user) = match keymap.bindings.get(def.id) {
            Some(c) => (Some(*c), true),
            None => (KeyChord::parse(def.shortcut), false),
        };
        if effective == Some(chord) {
            out.uses.push(ChordUse {
                id: def.id,
                title: def.title,
                scope: if user {
                    keymap.scope_of(def.id)
                } else {
                    builtin_scope(def.id)
                },
                user,
            });
        }
    }
    for (keys, what) in FIXED_EDITOR_KEYS.iter().chain(SAFETY_KEYS) {
        if KeyChord::parse(keys) == Some(chord) && !out.fixed.contains(what) {
            out.fixed.push(what);
        }
    }
    if let Some(action) = crate::os_input::app_action_for(chord, os) {
        let label = action.mac_conflict_label();
        if !out.fixed.contains(&label) {
            out.fixed.push(label);
        }
    }
    let uses = &out.uses;
    // Two built-in shortcuts never conflict: their panel arbitrates (W moves the gizmo, held with
    // the right mouse button it flies). A user binding collides with any use in a clashing scope.
    out.conflict = uses.iter().enumerate().any(|(i, a)| {
        uses[i + 1..]
            .iter()
            .any(|b| (a.user || b.user) && scopes_clash(a.scope, b.scope))
    }) || (!out.fixed.is_empty() && uses.iter().any(|u| u.user));
    out
}

/// A key's color in the keyboard map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyState {
    /// No command uses the key with the chosen modifiers.
    Unbound,
    /// One or more commands use it, none colliding.
    Bound,
    /// Two uses collide ([`ChordLookup::conflict`]).
    Conflict,
}

/// The keyboard map's rows (a 60 % layout plus the function, navigation and arrow keys).
pub const KEYBOARD_ROWS: &[&[egui::Key]] = {
    use egui::Key as K;
    &[
        &[
            K::Escape,
            K::F1,
            K::F2,
            K::F3,
            K::F4,
            K::F5,
            K::F6,
            K::F7,
            K::F8,
            K::F9,
            K::F10,
            K::F11,
            K::F12,
        ],
        &[
            K::Backtick,
            K::Num1,
            K::Num2,
            K::Num3,
            K::Num4,
            K::Num5,
            K::Num6,
            K::Num7,
            K::Num8,
            K::Num9,
            K::Num0,
            K::Minus,
            K::Equals,
            K::Backspace,
        ],
        &[
            K::Tab,
            K::Q,
            K::W,
            K::E,
            K::R,
            K::T,
            K::Y,
            K::U,
            K::I,
            K::O,
            K::P,
            K::OpenBracket,
            K::CloseBracket,
            K::Backslash,
        ],
        &[
            K::A,
            K::S,
            K::D,
            K::F,
            K::G,
            K::H,
            K::J,
            K::K,
            K::L,
            K::Semicolon,
            K::Quote,
            K::Enter,
        ],
        &[
            K::Z,
            K::X,
            K::C,
            K::V,
            K::B,
            K::N,
            K::M,
            K::Comma,
            K::Period,
            K::Slash,
        ],
        &[
            K::Space,
            K::Insert,
            K::Delete,
            K::Home,
            K::End,
            K::PageUp,
            K::PageDown,
            K::ArrowLeft,
            K::ArrowUp,
            K::ArrowDown,
            K::ArrowRight,
        ],
    ]
};

/// The state of every key of [`KEYBOARD_ROWS`] with the modifiers `command`, `shift`, `alt` held.
#[must_use]
pub fn key_states(
    keymap: &CommandKeymap,
    command: bool,
    shift: bool,
    alt: bool,
) -> Vec<(egui::Key, KeyState)> {
    KEYBOARD_ROWS
        .iter()
        .flat_map(|row| row.iter())
        .map(|&key| {
            let found = lookup(
                keymap,
                KeyChord {
                    command,
                    shift,
                    alt,
                    key,
                },
            );
            let state = if found.conflict {
                KeyState::Conflict
            } else if found.uses.is_empty() {
                KeyState::Unbound
            } else {
                KeyState::Bound
            };
            (key, state)
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Presets (ADR-7767)

/// The directory of user presets inside the user config directory.
pub const KEYMAP_PRESETS_DIR: &str = "keymaps";
/// The file-name ending of a user preset (`<name>.editor_keymap.ron`).
pub const PRESET_SUFFIX: &str = ".editor_keymap.ron";

/// The built-in `Laptop` preset for keyboards without a navigation block: Drop to floor moves from
/// End to Alt+Down (viewport) and the Outliner's Delete also answers Backspace. The view keys are
/// not keymap commands (egui 0.36 reports a numpad digit as the main-row digit key), so the preset
/// text moves none; [`apply_preset`] selects the `numpad` viewport navigation preset instead (the
/// number row as a keypad), and `Default` puts the preference's preset back (KI-ED-064).
pub const LAPTOP_PRESET: &str = r#"(
    format_version: 1,
    bindings: {
        "outliner:outliner.delete": "Backspace",
        "viewport:selection.drop_to_floor": "Alt+ArrowDown",
    },
)"#;

/// The built-in presets: name and file text (`Default` has no user shortcuts).
pub const BUILTIN_PRESETS: &[(&str, &str)] = &[
    ("Default", "(format_version: 1, bindings: {})"),
    ("Laptop", LAPTOP_PRESET),
];

/// One preset the Keymap tab and `editor.keymap_preset_list` offer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeymapPreset {
    /// The name.
    pub name: String,
    /// Whether it ships with the editor (it cannot be overwritten).
    pub builtin: bool,
    /// The user file, for a user preset.
    pub path: Option<PathBuf>,
}

/// Why a preset call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresetError {
    /// The agent error code: `preset_name`, `preset_builtin`, `preset_unknown`, `no_user_config`,
    /// or a [`KeymapError::code`].
    pub code: &'static str,
    /// What to show.
    pub message: String,
}

impl std::fmt::Display for PresetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Whether `name` can name a user preset: 1 to 64 letters, digits, spaces, `-` or `_`, not
/// starting with a space.
#[must_use]
pub fn valid_preset_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with(' ')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_'))
}

/// The user presets directory (`None` when the editor keeps no per-user files).
#[must_use]
pub fn presets_dir(paths: Option<&EditorConfigPaths>) -> Option<PathBuf> {
    paths?.dir.as_ref().map(|d| d.join(KEYMAP_PRESETS_DIR))
}

/// The built-in presets, then the user presets in `dir` by name (a user file named like a built-in
/// is skipped).
#[must_use]
pub fn list_presets(dir: Option<&Path>) -> Vec<KeymapPreset> {
    let mut out: Vec<KeymapPreset> = BUILTIN_PRESETS
        .iter()
        .map(|(name, _)| KeymapPreset {
            name: (*name).to_owned(),
            builtin: true,
            path: None,
        })
        .collect();
    let mut user = Vec::new();
    if let Some(dir) = dir
        && let Ok(entries) = std::fs::read_dir(dir)
    {
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(PRESET_SUFFIX))
            else {
                continue;
            };
            if valid_preset_name(name) && !BUILTIN_PRESETS.iter().any(|(b, _)| b.eq_ignore_ascii_case(name)) {
                user.push(KeymapPreset {
                    name: name.to_owned(),
                    builtin: false,
                    path: Some(path.clone()),
                });
            }
        }
    }
    user.sort_by(|a, b| a.name.cmp(&b.name));
    out.extend(user);
    out
}

/// The text of preset `name` (built-in or a file in `dir`).
///
/// # Errors
///
/// `preset_unknown` for no such preset, `keymap_io` when the file cannot be read.
pub fn preset_text(dir: Option<&Path>, name: &str) -> Result<String, PresetError> {
    if let Some((_, text)) = BUILTIN_PRESETS.iter().find(|(b, _)| *b == name) {
        return Ok((*text).to_owned());
    }
    let unknown = || PresetError {
        code: "preset_unknown",
        message: format!("no keymap preset is called {name:?}"),
    };
    if !valid_preset_name(name) {
        return Err(unknown());
    }
    let path = dir.ok_or_else(unknown)?.join(format!("{name}{PRESET_SUFFIX}"));
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(unknown()),
        Err(e) => Err(PresetError {
            code: "keymap_io",
            message: format!("cannot read {}: {e}", path.display()),
        }),
    }
}

/// Replaces the keymap with preset `name` at once (no restart; the shell then saves it as the
/// user's keymap). Answers the import report.
///
/// # Errors
///
/// [`preset_text`]'s, or the preset's [`KeymapError`] code.
pub fn apply_preset(world: &mut World, name: &str) -> Result<ImportReport, PresetError> {
    let dir = presets_dir(world.get_resource::<EditorConfigPaths>());
    let text = preset_text(dir.as_deref(), name)?;
    let current = world.get_resource::<CommandKeymap>().cloned().unwrap_or_default();
    let to_error = |e: KeymapError| PresetError {
        code: e.code(),
        message: format!("preset {name}: {e}"),
    };
    let report = import_keymap(&current, &text, ImportMode::Replace).map_err(to_error)?;
    // Replace: the preset's entries for unknown commands replace the current ones too.
    let unknown = parse_keymap(&text).map_err(to_error)?.unknown;
    world.insert_resource(report.keymap.clone());
    let mut store = world.get_resource_or_insert_with(KeymapStore::default);
    store.active_preset = Some(name.to_owned());
    store.preset_keymap = Some(PresetKeymap::of(&report.keymap));
    store.unknown = unknown;
    apply_builtin_nav_preset(world, name);
    Ok(report)
}

/// The viewport navigation preset a built-in keymap preset selects (KI-ED-064): `Laptop` has no
/// numeric keypad, so it turns on `numpad` (the number row as a keypad: 5 front, 8 top, 2 bottom,
/// 6 and 4 the sides, 0 perspective, Alt for the opposite view). `Default` puts the user's
/// `camera.navigation_preset` preference back. A user preset leaves navigation alone.
fn apply_builtin_nav_preset(world: &mut World, name: &str) {
    use crate::editor_prefs::{EditorPreferences, PrefValue};
    let nav = if name.eq_ignore_ascii_case("Laptop") {
        "numpad".to_owned()
    } else if name.eq_ignore_ascii_case("Default") {
        world.get_resource::<EditorPreferences>().map_or_else(
            || "regia_default".to_owned(),
            |p| p.text("camera.navigation_preset"), // l10n: verbatim
        )
    } else {
        return;
    };
    crate::camera_nav::apply_pref(world, "camera.navigation_preset", &PrefValue::Text(nav));
}

/// Saves the current keymap as user preset `name`; answers the file.
///
/// # Errors
///
/// `preset_name` for a bad name, `preset_builtin` for a built-in's name, `no_user_config` without a
/// user directory, `keymap_io` when the write fails.
pub fn save_preset(world: &mut World, name: &str) -> Result<PathBuf, PresetError> {
    if !valid_preset_name(name) {
        return Err(PresetError {
            code: "preset_name",
            message: format!("{name:?} is not a preset name (1 to 64 letters, digits, spaces, - or _)"),
        });
    }
    if BUILTIN_PRESETS.iter().any(|(b, _)| b.eq_ignore_ascii_case(name)) {
        return Err(PresetError {
            code: "preset_builtin",
            message: format!("{name} is a built-in preset and cannot be overwritten"),
        });
    }
    let dir = presets_dir(world.get_resource::<EditorConfigPaths>()).ok_or_else(|| PresetError {
        code: "no_user_config",
        message: "this editor keeps no per-user files".to_owned(),
    })?;
    std::fs::create_dir_all(&dir).map_err(|e| PresetError {
        code: "keymap_io",
        message: format!("cannot create {}: {e}", dir.display()),
    })?;
    let path = dir.join(format!("{name}{PRESET_SUFFIX}"));
    let keymap = world.get_resource::<CommandKeymap>().cloned().unwrap_or_default();
    let unknown = world
        .get_resource::<KeymapStore>()
        .map(|s| s.unknown.clone())
        .unwrap_or_default();
    crate::level_io::write_atomic(&path, keymap_to_text(&keymap, &unknown).as_bytes()).map_err(|e| {
        PresetError {
            code: "keymap_io",
            message: e,
        }
    })?;
    let mut store = world.get_resource_or_insert_with(KeymapStore::default);
    store.active_preset = Some(name.to_owned());
    store.preset_keymap = Some(PresetKeymap::of(&keymap));
    Ok(path)
}

// ---------------------------------------------------------------------------------------------
// Agent methods: editor.keymap_lookup, editor.keymap_preset_list, _apply, _save

type Handler =
    fn(&mut World, &serde_json::Value) -> Result<serde_json::Value, regia_agent::protocol::RpcError>;

fn rpc_bad(code: &str, message: impl Into<String>, hint: &str) -> regia_agent::protocol::RpcError {
    regia_agent::protocol::RpcError::new(regia_agent::protocol::INVALID_PARAMS, code, message, hint)
}

/// The JSON of a [`ChordLookup`].
#[must_use]
pub fn lookup_json(found: &ChordLookup) -> serde_json::Value {
    serde_json::json!({
        "keys": found.keys,
        "commands": found.uses.iter().map(|u| serde_json::json!({
            "id": u.id,
            "title": u.title,
            "scope": u.scope.name(),
            "user": u.user,
        })).collect::<Vec<_>>(),
        "fixed": found.fixed,
        "conflict": found.conflict,
    })
}

/// `editor.keymap_lookup { chord }`.
fn keymap_lookup(
    world: &mut World,
    params: &serde_json::Value,
) -> Result<serde_json::Value, regia_agent::protocol::RpcError> {
    let chord = params
        .get("chord")
        .and_then(serde_json::Value::as_str)
        .and_then(KeyChord::parse)
        .ok_or_else(|| {
            rpc_bad(
                "bad_binding",
                "`chord` must be a key chord like \"Ctrl+Shift+K\"",
                "modifiers Ctrl (Cmd), Alt, Shift, then one key such as K, F5 or Space",
            )
        })?;
    let keymap = world.get_resource::<CommandKeymap>().cloned().unwrap_or_default();
    Ok(lookup_json(&lookup(&keymap, chord)))
}

/// The modifiers a press of `chord`'s modifier keys reports on `os`: the primary modifier is
/// Cmd on macOS and Ctrl elsewhere, and egui sets `command` for either.
#[must_use]
pub fn press_modifiers(chord: KeyChord, os: crate::os_input::KeyOs) -> egui::Modifiers {
    let mac = os == crate::os_input::KeyOs::Mac;
    egui::Modifiers {
        alt: chord.alt,
        ctrl: chord.command && !mac,
        shift: chord.shift,
        mac_cmd: chord.command && mac,
        command: chord.command,
    }
}

/// Every command a key press fires in any scope ([`press_fires`] against each command's
/// effective chord: the user binding, else the built-in shortcut).
#[must_use]
pub fn press_uses(
    keymap: &CommandKeymap,
    key: egui::Key,
    physical_key: Option<egui::Key>,
    modifiers: egui::Modifiers,
    physical: bool,
) -> Vec<ChordUse> {
    COMMANDS
        .iter()
        .filter_map(|def| {
            let (chord, user) = match keymap.bindings.get(def.id) {
                Some(c) => (*c, true),
                None => (KeyChord::parse(def.shortcut)?, false),
            };
            press_fires(chord, key, physical_key, modifiers, physical).then(|| ChordUse {
                id: def.id,
                title: def.title,
                scope: if user {
                    keymap.scope_of(def.id)
                } else {
                    builtin_scope(def.id)
                },
                user,
            })
        })
        .collect()
}

/// `editor.keymap_match { press, position?, physical?, letter_positions?, os? }`: what a key press
/// records in the shortcut editor and which commands it fires.
fn keymap_match(
    world: &mut World,
    params: &serde_json::Value,
) -> Result<serde_json::Value, regia_agent::protocol::RpcError> {
    let press = params
        .get("press")
        .and_then(serde_json::Value::as_str)
        .and_then(KeyChord::parse)
        .ok_or_else(|| {
            rpc_bad(
                "bad_binding",
                "`press` must be a key chord like \"Ctrl+A\" (the key the layout produced)",
                "modifiers Ctrl (Cmd), Alt, Shift, then one key such as A, F5 or Space",
            )
        })?;
    let position = match params.get("position").filter(|v| !v.is_null()) {
        None => None,
        Some(v) => Some(v.as_str().and_then(egui::Key::from_name).ok_or_else(|| {
            rpc_bad(
                "bad_key",
                "`position` must be one key name such as \"Q\"",
                "the key at the same position on a US layout",
            )
        })?),
    };
    let os = match params.get("os").filter(|v| !v.is_null()) {
        None => crate::os_input::KeyOs::host(),
        Some(v) => v
            .as_str()
            .and_then(crate::os_input::KeyOs::from_name)
            .ok_or_else(|| {
                rpc_bad(
                    "bad_os",
                    "`os` must be \"macos\" or \"other\"",
                    "omit it for this machine",
                )
            })?,
    };
    let physical = params
        .get("physical")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or_else(|| physical_keys(world));
    let letters = params
        .get("letter_positions")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or_else(|| crate::letter_keys::letter_positions(world));
    let modifiers = press_modifiers(press, os);
    // The input hook gives a press its key before anything reads it (`crate::letter_keys`).
    let key = if letters {
        crate::letter_keys::letter_key(press.key, position, modifiers)
    } else {
        press.key
    };
    let keymap = world.get_resource::<CommandKeymap>().cloned().unwrap_or_default();
    let recorded = recorded_chord(key, position, modifiers, physical).label();
    let label = crate::letter_keys::LabelRule {
        letters,
        physical,
        ..crate::letter_keys::LabelRule::of(world)
    }
    .relabel(&recorded, true);
    let mut fires = press_uses(&keymap, key, position, modifiers, physical)
        .iter()
        .map(|u| serde_json::json!({ "id": u.id, "scope": u.scope.name(), "user": u.user }))
        .collect::<Vec<_>>();
    fires.extend(
        crate::extension::actions::matching_shortcuts(world, key, position, modifiers, physical)
            .into_iter()
            .map(|(id, user)| serde_json::json!({ "id": id, "scope": "global", "user": user })),
    );
    Ok(serde_json::json!({
        "physical_keys": physical,
        "letter_positions": letters,
        "recorded": recorded,
        "label": label,
        "fires": fires,
    }))
}

fn presets_json(world: &World) -> serde_json::Value {
    let dir = presets_dir(world.get_resource::<EditorConfigPaths>());
    let active = KeymapStore::active_preset_in(world);
    serde_json::json!({
        "presets": list_presets(dir.as_deref()).iter().map(|p| serde_json::json!({
            "name": p.name,
            "builtin": p.builtin,
            "path": p.path.as_ref().map(|p| p.display().to_string()),
        })).collect::<Vec<_>>(),
        "dir": dir.as_ref().map(|d| d.display().to_string()),
        "active": active,
    })
}

fn preset_name(params: &serde_json::Value) -> Result<String, regia_agent::protocol::RpcError> {
    params
        .get("name")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| {
            rpc_bad(
                "preset_name",
                "`name` is required",
                "see editor.keymap_preset_list",
            )
        })
}

/// `editor.keymap_preset_list`.
fn keymap_preset_list(
    world: &mut World,
    _params: &serde_json::Value,
) -> Result<serde_json::Value, regia_agent::protocol::RpcError> {
    Ok(presets_json(world))
}

/// `editor.keymap_preset_apply { name }`.
fn keymap_preset_apply(
    world: &mut World,
    params: &serde_json::Value,
) -> Result<serde_json::Value, regia_agent::protocol::RpcError> {
    let name = preset_name(params)?;
    let report = apply_preset(world, &name)
        .map_err(|e| rpc_bad(e.code, e.message, "see editor.keymap_preset_list"))?;
    let mut out = presets_json(world);
    out["applied"] = serde_json::json!(
        report
            .applied
            .iter()
            .map(|(id, keys)| serde_json::json!({ "id": id, "keys": keys }))
            .collect::<Vec<_>>()
    );
    out["problems"] = serde_json::json!(
        report
            .problems
            .iter()
            .map(|p| serde_json::json!({ "kind": p.kind(), "message": p.message() }))
            .collect::<Vec<_>>()
    );
    Ok(out)
}

/// `editor.keymap_preset_save { name }`.
fn keymap_preset_save(
    world: &mut World,
    params: &serde_json::Value,
) -> Result<serde_json::Value, regia_agent::protocol::RpcError> {
    let name = preset_name(params)?;
    let path = save_preset(world, &name)
        .map_err(|e| rpc_bad(e.code, e.message, "names: letters, digits, spaces, - and _"))?;
    let mut out = presets_json(world);
    out["saved_to"] = serde_json::json!(path.display().to_string());
    Ok(out)
}

/// The keymap lookup and preset methods, installed by `agent_ext::all_methods`.
#[must_use]
pub fn methods() -> Vec<(regia_agent::schema::MethodSchema, Handler)> {
    use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
    const NAME: ParamSchema = ParamSchema {
        name: "name",
        kind: "string",
        required: true,
        description: "The preset name: Default, Laptop, or a user preset (letters, digits, spaces, - and _).",
    };
    vec![
        (
            MethodSchema {
                name: "editor.keymap_lookup",
                tool: "keymap_lookup",
                description: "Every command a key chord runs, in any scope (user bindings and the built-in shortcuts the user did not move), plus the fixed and safety keys on it, and whether two uses collide. The Keymap tab's \"Press a key…\" search and keyboard map show the same.",
                params: &[ParamSchema {
                    name: "chord",
                    kind: "string",
                    required: true,
                    description: "A chord such as \"Ctrl+Shift+K\", \"X\" or \"F1\".",
                }],
                result: "{ keys, commands: [{ id, title, scope, user }], fixed, conflict }",
                mutating: false,
                permission: Permission::Read,
            },
            keymap_lookup as Handler,
        ),
        (
            MethodSchema {
                name: "editor.keymap_preset_list",
                tool: "keymap_preset_list",
                description: "The keymap presets: the built-in Default and Laptop, then the user presets in <user config>/regia/keymaps/<name>.editor_keymap.ron, and the one applied last.",
                params: &[],
                result: "{ presets: [{ name, builtin, path }], dir, active }",
                mutating: false,
                permission: Permission::Read,
            },
            keymap_preset_list as Handler,
        ),
        (
            MethodSchema {
                name: "editor.keymap_preset_apply",
                tool: "keymap_preset_apply",
                description: "Replace the keymap with a preset at once (no restart); the editor then saves it as the user's keymap. preset_unknown for no such preset.",
                params: &[NAME],
                result: "the editor.keymap_preset_list result plus applied: [{ id, keys }], problems",
                mutating: true,
                permission: Permission::EditScene,
            },
            keymap_preset_apply as Handler,
        ),
        (
            MethodSchema {
                name: "editor.keymap_preset_save",
                tool: "keymap_preset_save",
                description: "Save the current keymap as a user preset. preset_name for a bad name, preset_builtin for Default or Laptop, no_user_config when the editor keeps no per-user files.",
                params: &[NAME],
                result: "the editor.keymap_preset_list result plus saved_to",
                mutating: true,
                permission: Permission::EditScene,
            },
            keymap_preset_save as Handler,
        ),
        (
            MethodSchema {
                name: "editor.keymap_match",
                tool: "keymap_match",
                description: "What a key press records in the shortcut editor and which commands it fires. press is the chord the layout produced; position is the key at the same place on a US layout. Without Ctrl or Cmd a letter key counts as the key at its position (the keymap.letter_positions preference, or letter_positions). With shortcuts matched by key position (the keymap.physical_keys preference, or physical) the position decides for every chord, so a binding works on the same keys on any layout. recorded uses US key names; label names the key the user's layout prints (editor.keyboard_labels). os picks the primary modifier (Cmd on macos, Ctrl on other); the stored chord spells it Ctrl on both. bad_binding, bad_key or bad_os for a bad parameter.",
                params: &[
                    ParamSchema {
                        name: "press",
                        kind: "string",
                        required: true,
                        description: "The pressed chord as the layout reports it, such as \"Ctrl+A\".",
                    },
                    ParamSchema {
                        name: "position",
                        kind: "string",
                        required: false,
                        description: "The key at the same position on a US layout, such as \"Q\" for an AZERTY A. Default: the pressed key.",
                    },
                    ParamSchema {
                        name: "physical",
                        kind: "boolean",
                        required: false,
                        description: "Match by key position. Default: the keymap.physical_keys preference.",
                    },
                    ParamSchema {
                        name: "letter_positions",
                        kind: "boolean",
                        required: false,
                        description: "Match letters without Ctrl or Cmd by key position. Default: the keymap.letter_positions preference.",
                    },
                    ParamSchema {
                        name: "os",
                        kind: "string",
                        required: false,
                        description: "\"macos\" or \"other\" (also linux, windows): which key the primary modifier is. Default: this machine.",
                    },
                ],
                result: "{ physical_keys, letter_positions, recorded, label, fires: [{ id, scope, user }] }",
                mutating: false,
                permission: Permission::Read,
            },
            keymap_match as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// An AZERTY keyboard: the key at the US `Q` position prints `A`.
    const AZERTY_A: (egui::Key, Option<egui::Key>) = (egui::Key::A, Some(egui::Key::Q));
    const QWERTY_Q: (egui::Key, Option<egui::Key>) = (egui::Key::Q, Some(egui::Key::Q));

    #[test]
    fn a_binding_fires_on_the_same_physical_keys_on_another_layout_and_os() {
        use crate::os_input::KeyOs;
        let mac = press_modifiers(chord("Ctrl+Q"), KeyOs::Mac);
        let linux = press_modifiers(chord("Ctrl+Q"), KeyOs::Other);
        assert!(mac.mac_cmd && !mac.ctrl && mac.command);
        assert!(linux.ctrl && !linux.mac_cmd && linux.command);

        // Recorded on an AZERTY Mac by key position: the US-position key and the primary modifier,
        // spelled the same as on Linux.
        let recorded = recorded_chord(AZERTY_A.0, AZERTY_A.1, mac, true);
        assert_eq!(recorded, chord("Ctrl+Q"));
        assert_eq!(recorded.label(), "Ctrl+Q");
        assert_eq!(recorded_chord(QWERTY_Q.0, QWERTY_Q.1, linux, true), recorded);

        // It fires on the same keys on a QWERTY Linux machine and on the AZERTY Mac.
        assert!(press_fires(recorded, QWERTY_Q.0, QWERTY_Q.1, linux, true));
        assert!(press_fires(recorded, AZERTY_A.0, AZERTY_A.1, mac, true));
        // Matched by the printed letter instead, the AZERTY key is an A, not the binding.
        assert!(!press_fires(recorded, AZERTY_A.0, AZERTY_A.1, mac, false));
        assert_eq!(
            recorded_chord(AZERTY_A.0, AZERTY_A.1, mac, false),
            chord("Ctrl+A")
        );
        // A backend that reports no position falls back to the printed key.
        assert!(press_fires(chord("Ctrl+A"), egui::Key::A, None, linux, true));
        // The primary modifier must match: Ctrl+Q does not fire on a bare Q or on Alt+Q.
        assert!(!press_fires(
            recorded,
            QWERTY_Q.0,
            QWERTY_Q.1,
            egui::Modifiers::NONE,
            true
        ));
        assert!(!press_fires(
            recorded,
            QWERTY_Q.0,
            QWERTY_Q.1,
            egui::Modifiers::ALT,
            true
        ));
    }

    #[test]
    fn physical_matching_consumes_the_press_and_keeps_the_others() {
        let press = |(key, physical_key): (egui::Key, Option<egui::Key>), modifiers| egui::Event::Key {
            key,
            physical_key,
            pressed: true,
            repeat: false,
            modifiers,
        };
        let ctrl = egui::Modifiers::COMMAND;
        let mut input = egui::InputState::default();
        input.events.extend([
            press(AZERTY_A, ctrl),
            egui::Event::Text("a".into()),
            press((egui::Key::W, Some(egui::Key::Z)), egui::Modifiers::NONE),
        ]);
        let mut logical = input.clone();
        assert!(consume_chord(&mut input, chord("Ctrl+Q"), true));
        assert_eq!(input.events.len(), 2, "only the firing press is consumed");
        assert!(!consume_chord(&mut logical, chord("Ctrl+Q"), false));
        assert_eq!(logical.events.len(), 3);

        // The shortcut editor takes the first press and the text it typed.
        let mut capture = egui::InputState::default();
        capture
            .events
            .extend([press(AZERTY_A, ctrl), egui::Event::Text("a".into())]);
        assert_eq!(
            take_key_press(&mut capture),
            Some((egui::Key::A, Some(egui::Key::Q), ctrl))
        );
        assert!(capture.events.is_empty());
    }

    #[test]
    fn keymap_match_reports_the_recorded_chord_and_the_commands() {
        let mut world = World::new();
        let mut keymap = CommandKeymap::default();
        keymap.bind("view.toggle_grid", chord("Ctrl+Shift+Q")).unwrap();
        world.insert_resource(keymap);
        let params = serde_json::json!({
            "press": "Ctrl+Shift+A", "position": "Q", "physical": true, "os": "macos"
        });
        let out = keymap_match(&mut world, &params).unwrap();
        assert_eq!(out["physical_keys"], true);
        assert_eq!(out["recorded"], "Ctrl+Shift+Q");
        assert!(
            out["fires"]
                .as_array()
                .unwrap()
                .iter()
                .any(|u| u["id"] == "view.toggle_grid"),
            "{out}"
        );
        let logical = keymap_match(
            &mut world,
            &serde_json::json!({ "press": "Ctrl+Shift+A", "position": "Q", "physical": false }),
        )
        .unwrap();
        assert_eq!(logical["recorded"], "Ctrl+Shift+A");
        assert!(
            !logical["fires"]
                .as_array()
                .unwrap()
                .iter()
                .any(|u| u["id"] == "view.toggle_grid")
        );
        for (params, code) in [
            (serde_json::json!({ "press": "Ctrl+" }), "bad_binding"),
            (serde_json::json!({ "press": "A", "position": "Nope" }), "bad_key"),
            (serde_json::json!({ "press": "A", "os": "beos" }), "bad_os"),
        ] {
            let err = keymap_match(&mut world, &params).unwrap_err();
            assert_eq!(
                err.data.as_ref().and_then(|d| d["code"].as_str()),
                Some(code),
                "{params}"
            );
        }
    }

    #[test]
    fn duplicate_chords_keep_the_first_id() {
        let text = r#"(format_version: 1, bindings: { "view.toggle_grid": "Ctrl+G", "view.toggle_labels": "ctrl+g" })"#;
        let read = parse_keymap(text).unwrap();
        assert_eq!(read.keymap.bindings.len(), 1);
        assert!(read.keymap.bindings.contains_key("view.toggle_grid"));
        assert_eq!(read.problems.len(), 1);
        assert_eq!(read.problems[0].kind(), "duplicate");
    }

    #[test]
    fn a_user_chord_on_undo_conflicts_until_undo_moves() {
        let mut k = CommandKeymap::default();
        k.bind("view.toggle_grid", KeyChord::parse("Ctrl+Z").unwrap())
            .unwrap();
        let c = conflicts(&k);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].command, "view.toggle_grid");
        assert!(c[0].shadows.contains("edit.undo"), "{c:?}");
        // Give undo another chord: its built-in no longer applies, nothing is shadowed.
        k.bind("edit.undo", KeyChord::parse("Alt+Z").unwrap()).unwrap();
        assert!(conflicts(&k).is_empty());
        k.bind("view.toggle_labels", KeyChord::parse("Ctrl+Y").unwrap())
            .unwrap();
        assert_eq!(conflicts(&k)[0].shadows, "edit.redo (second key)");
    }

    fn chord(text: &str) -> KeyChord {
        KeyChord::parse(text).unwrap()
    }

    #[test]
    fn one_chord_in_two_scopes_keeps_both_and_conflicts_only_within_a_scope() {
        let mut k = CommandKeymap::default();
        assert_eq!(
            k.bind_in("view.toggle_grid", chord("X"), ShortcutScope::Viewport),
            Ok(None)
        );
        // X in the timeline does not take it from the viewport binding.
        assert_eq!(
            k.bind_in("view.toggle_labels", chord("X"), ShortcutScope::Timeline),
            Ok(None)
        );
        assert_eq!(k.bindings.len(), 2);
        assert!(conflicts(&k).is_empty(), "{:?}", conflicts(&k));
        // In the same scope the chord moves, as before scopes.
        assert_eq!(
            k.bind_in("view.toggle_realtime", chord("X"), ShortcutScope::Timeline),
            Ok(Some("view.toggle_labels"))
        );
        // A global X conflicts with both scoped ones.
        k.bind_in("view.toggle_audio_gizmos", chord("X"), ShortcutScope::Global)
            .unwrap();
        let c = conflicts(&k);
        assert_eq!(c.len(), 2, "{c:?}");
        assert!(c.iter().all(|c| c.shadows.contains("view.toggle_audio_gizmos")));
    }

    #[test]
    fn the_focused_scope_wins_then_global_and_typing_runs_only_text_bindings() {
        let mut k = CommandKeymap::default();
        k.bind_in("view.toggle_grid", chord("X"), ShortcutScope::Viewport)
            .unwrap();
        k.bind_in("view.toggle_labels", chord("X"), ShortcutScope::Timeline)
            .unwrap();
        k.bind_in("view.toggle_realtime", chord("Y"), ShortcutScope::Global)
            .unwrap();
        k.bind_in("view.toggle_audio_gizmos", chord("Y"), ShortcutScope::Viewport)
            .unwrap();
        assert_eq!(
            resolve(&k, ShortcutScope::Viewport, chord("X")),
            Some("view.toggle_grid")
        );
        assert_eq!(
            resolve(&k, ShortcutScope::Timeline, chord("X")),
            Some("view.toggle_labels")
        );
        assert_eq!(resolve(&k, ShortcutScope::Outliner, chord("X")), None);
        assert_eq!(
            resolve(&k, ShortcutScope::Viewport, chord("Y")),
            Some("view.toggle_audio_gizmos")
        );
        assert_eq!(
            resolve(&k, ShortcutScope::Outliner, chord("Y")),
            Some("view.toggle_realtime")
        );
        assert_eq!(
            resolve(&k, ShortcutScope::Text, chord("Y")),
            None,
            "global keys wait while typing"
        );
        // F1 works everywhere, typing included.
        assert_eq!(
            resolve(&k, ShortcutScope::Text, chord("F1")),
            Some("help.context")
        );
    }

    #[test]
    fn safety_keys_cannot_be_bound_in_a_scope() {
        let mut k = CommandKeymap::default();
        for keys in ["Ctrl+S", "Ctrl+Z", "Ctrl+Y", "Ctrl+Shift+Z", "Escape"] {
            assert_eq!(
                k.bind_in("view.toggle_grid", chord(keys), ShortcutScope::Viewport),
                Err(BindError::SafetyKey),
                "{keys}"
            );
        }
        assert!(k.bindings.is_empty());
        // Globally they bind (and are reported as conflicts) as before.
        assert!(
            k.bind_in("view.toggle_grid", chord("Ctrl+S"), ShortcutScope::Global)
                .is_ok()
        );
    }

    #[test]
    fn scoped_bindings_round_trip_through_the_file() {
        let mut k = CommandKeymap::default();
        k.bind_in("view.toggle_grid", chord("X"), ShortcutScope::Viewport)
            .unwrap();
        k.bind_in("view.toggle_labels", chord("X"), ShortcutScope::Timeline)
            .unwrap();
        k.bind("view.toggle_realtime", chord("Ctrl+G")).unwrap();
        let text = keymap_to_text(&k, &UnknownBindings::default());
        assert!(text.contains("\"viewport:view.toggle_grid\""), "{text}");
        assert!(text.contains("format_version: 2"), "{text}");
        let read = parse_keymap(&text).unwrap();
        assert!(read.problems.is_empty(), "{:?}", read.problems);
        assert_eq!(read.keymap.bindings, k.bindings);
        assert_eq!(read.keymap.scopes, k.scopes);
        // An unknown scope is kept for write-back, like an unknown command.
        let read =
            parse_keymap(r#"(format_version: 1, bindings: { "wing:view.toggle_grid": "X" })"#).unwrap();
        assert!(read.unknown.keys.contains_key("wing:view.toggle_grid"));
        // A safety key in a scope is dropped with a problem.
        let read =
            parse_keymap(r#"(format_version: 1, bindings: { "viewport:view.toggle_grid": "Ctrl+S" })"#)
                .unwrap();
        assert_eq!(read.problems[0].kind(), "safety_key");
    }

    #[test]
    fn lookup_lists_every_use_and_holds_do_not_collide() {
        let k = CommandKeymap::default();
        let w = lookup(&k, chord("W"));
        let ids: Vec<&str> = w.uses.iter().map(|u| u.id).collect();
        assert!(
            ids.contains(&"gizmo.translate") && ids.contains(&"camera.fly_forward"),
            "{ids:?}"
        );
        assert!(
            w.uses
                .iter()
                .all(|u| u.scope == ShortcutScope::Viewport && !u.user)
        );
        assert!(!w.conflict, "the fly key is held, the gizmo key pressed");
        assert_eq!(lookup(&k, chord("Ctrl+S")).fixed, ["save"]);
        let states = key_states(&k, false, false, false);
        assert_eq!(
            states.iter().find(|(key, _)| *key == egui::Key::W).map(|s| s.1),
            Some(KeyState::Bound)
        );
        assert_eq!(
            states.iter().find(|(key, _)| *key == egui::Key::J).map(|s| s.1),
            Some(KeyState::Unbound)
        );
        let mut k = CommandKeymap::default();
        k.bind_in("view.toggle_grid", chord("W"), ShortcutScope::Viewport)
            .unwrap();
        let states = key_states(&k, false, false, false);
        assert_eq!(
            states.iter().find(|(key, _)| *key == egui::Key::W).map(|s| s.1),
            Some(KeyState::Conflict)
        );
    }

    /// A keymap file with a typo is reported and not replaced by the next shortcut edit.
    #[test]
    fn a_keymap_file_that_does_not_parse_is_never_replaced() {
        let dir = regia_test_utils::unique_temp_dir("keymap-broken");
        std::fs::create_dir_all(&dir).unwrap();
        let mut world = World::new();
        world.insert_resource(EditorConfigPaths::at(&dir));
        let path = world.resource::<EditorConfigPaths>().keymap_file().unwrap();
        let broken = "(format_version: 1, bindings: {\"view.toggle_grid\": \"Ctrl+G\"}";
        std::fs::write(&path, broken).unwrap();
        load_keymap(&mut world);
        assert!(world.resource::<KeymapStore>().read_only.is_some());
        assert!(!world.resource::<KeymapStore>().problems.is_empty());
        let _ = world
            .resource_mut::<CommandKeymap>()
            .bind("view.toggle_grid", chord("Ctrl+Shift+G"));
        assert!(
            !persist_keymap(&mut world),
            "no write over a file that did not parse"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn presets_list_apply_and_save_without_a_restart() {
        let dir = regia_test_utils::unique_temp_dir("keymap-presets");
        let mut world = World::new();
        world.insert_resource(EditorConfigPaths::at(&dir));
        let names: Vec<String> = list_presets(presets_dir(world.get_resource()).as_deref())
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(names, ["Default", "Laptop"]);
        let report = apply_preset(&mut world, "Laptop").unwrap();
        assert!(report.problems.is_empty(), "{:?}", report.problems);
        let k = world.resource::<CommandKeymap>().clone();
        assert_eq!(
            k.bindings.get("selection.drop_to_floor"),
            Some(&chord("Alt+ArrowDown"))
        );
        assert_eq!(k.scope_of("outliner.delete"), ShortcutScope::Outliner);
        // KI-ED-064: the Laptop preset also selects the number-row view keys; Default undoes it.
        assert_eq!(
            world.resource::<crate::camera_nav::CameraNav>().preset,
            crate::camera_nav::NavPreset::Numpad
        );
        apply_preset(&mut world, "Default").unwrap();
        assert_eq!(
            world.resource::<crate::camera_nav::CameraNav>().preset,
            crate::camera_nav::NavPreset::RegiaDefault
        );
        apply_preset(&mut world, "Laptop").unwrap();
        let path = save_preset(&mut world, "My laptop").unwrap();
        assert!(
            path.ends_with("keymaps/My laptop.editor_keymap.ron"),
            "{}",
            path.display()
        );
        apply_preset(&mut world, "Default").unwrap();
        assert!(world.resource::<CommandKeymap>().bindings.is_empty());
        apply_preset(&mut world, "My laptop").unwrap();
        assert_eq!(world.resource::<CommandKeymap>().bindings, k.bindings);
        assert_eq!(
            world.resource::<KeymapStore>().active_preset.as_deref(),
            Some("My laptop")
        );
        assert_eq!(
            save_preset(&mut world, "laptop").unwrap_err().code,
            "preset_builtin"
        );
        assert_eq!(save_preset(&mut world, "../x").unwrap_err().code, "preset_name");
        assert_eq!(
            apply_preset(&mut world, "Nope").unwrap_err().code,
            "preset_unknown"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn press(ctx: &egui::Context, world: &mut World, key: egui::Key, frame: f64) {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            time: Some(frame / 60.0),
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            crate::command_palette::show(ui.ctx(), world, false);
        });
        out.textures_delta.clear();
    }

    /// X bound in the viewport and X in the timeline to different commands;
    /// each fires only with its panel focused, through the palette's real key handler.
    #[test]
    fn x_in_viewport_and_x_in_timeline_fire_only_with_their_panel_focused() {
        use crate::shell::Panel;
        use crate::viewport::ViewportSettings;
        let mut world = World::new();
        let mut k = CommandKeymap::default();
        k.bind_in("view.toggle_grid", chord("X"), ShortcutScope::Viewport)
            .unwrap();
        k.bind_in("view.toggle_labels", chord("X"), ShortcutScope::Timeline)
            .unwrap();
        world.insert_resource(k);
        let start = ViewportSettings::default();
        let ctx = egui::Context::default();
        world.insert_resource(FocusedPanel(Some(Panel::Viewport)));
        press(&ctx, &mut world, egui::Key::X, 1.0);
        let s = world.resource::<ViewportSettings>().clone();
        assert_eq!(
            (s.grid, s.labels),
            (!start.grid, start.labels),
            "viewport X toggles the grid only"
        );
        world.insert_resource(FocusedPanel(Some(Panel::SeqCurves)));
        press(&ctx, &mut world, egui::Key::X, 2.0);
        let s = world.resource::<ViewportSettings>().clone();
        assert_eq!(
            (s.grid, s.labels),
            (!start.grid, !start.labels),
            "timeline X toggles labels only"
        );
        world.insert_resource(FocusedPanel(Some(Panel::Outliner)));
        press(&ctx, &mut world, egui::Key::X, 3.0);
        let after = world.resource::<ViewportSettings>();
        assert_eq!(
            (after.grid, after.labels),
            (s.grid, s.labels),
            "no X binding in the outliner"
        );
    }

    #[test]
    fn a_captured_press_runs_no_shortcut() {
        let mut world = World::new();
        let mut k = CommandKeymap::default();
        k.bind("view.toggle_grid", chord("X")).unwrap();
        world.insert_resource(k);
        world.insert_resource(ChordCapture {
            active: true,
            captured: None,
            armed_frame: 0,
        });
        let ctx = egui::Context::default();
        press(&ctx, &mut world, egui::Key::X, 1.0);
        assert_eq!(world.resource::<ChordCapture>().captured, Some(chord("X")));
        assert!(
            world
                .get_resource::<crate::viewport::ViewportSettings>()
                .is_none(),
            "the grid did not toggle"
        );
    }

    #[test]
    fn a_global_chord_with_more_modifiers_beats_a_plainer_scoped_one() {
        let mut k = CommandKeymap::default();
        k.bind_in("view.toggle_grid", chord("X"), ShortcutScope::Viewport)
            .unwrap();
        k.bind_in("view.toggle_labels", chord("Shift+X"), ShortcutScope::Global)
            .unwrap();
        let order: Vec<&str> = dispatch_order(&k, ShortcutScope::Viewport)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(order[0], "view.toggle_labels", "{order:?}");
        // An equal chord: the focused scope first.
        k.bind_in("view.toggle_realtime", chord("X"), ShortcutScope::Global)
            .unwrap();
        assert_eq!(
            resolve(&k, ShortcutScope::Viewport, chord("X")),
            Some("view.toggle_grid")
        );
    }

    #[test]
    fn rebinding_a_viewport_command_keeps_it_in_the_viewport() {
        let mut k = CommandKeymap::default();
        k.bind("gizmo.translate", chord("T")).unwrap();
        assert_eq!(k.scope_of("gizmo.translate"), ShortcutScope::Viewport);
        k.bind("view.toggle_grid", chord("G")).unwrap();
        assert_eq!(k.scope_of("view.toggle_grid"), ShortcutScope::Global);
        // A user press binding on a held fly key's chord collides (pressing A while flying runs it).
        let mut k = CommandKeymap::default();
        k.bind_in("view.toggle_grid", chord("A"), ShortcutScope::Viewport)
            .unwrap();
        assert!(conflicts(&k)[0].shadows.contains("camera.fly_left"));
        assert!(lookup(&k, chord("A")).conflict);
    }

    #[test]
    fn a_command_bound_in_two_scopes_keeps_the_second_entry_for_write_back() {
        let text =
            r#"(format_version: 1, bindings: { "view.toggle_grid": "G", "viewport:view.toggle_grid": "X" })"#;
        let read = parse_keymap(text).unwrap();
        assert_eq!(read.keymap.bindings.len(), 1);
        assert_eq!(
            read.unknown
                .keys
                .get("viewport:view.toggle_grid")
                .map(String::as_str),
            Some("X")
        );
        let back = keymap_to_text(&read.keymap, &read.unknown);
        assert!(back.contains("\"viewport:view.toggle_grid\""), "{back}");
    }

    #[test]
    fn a_capture_whose_tab_stops_drawing_expires_and_eats_no_key() {
        let mut world = World::new();
        let mut k = CommandKeymap::default();
        k.bind("view.toggle_grid", chord("X")).unwrap();
        world.insert_resource(k);
        world.insert_resource(ChordCapture {
            active: true,
            captured: None,
            armed_frame: 0,
        });
        let ctx = egui::Context::default();
        // Frames 0 and 1 draw no Keymap tab (nothing re-arms the capture); at frame 2 it has expired.
        for _ in 0..2 {
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                crate::command_palette::show(ui.ctx(), &mut world, false);
            });
            out.textures_delta.clear();
        }
        assert!(
            world.resource::<ChordCapture>().active,
            "still pending one frame after arming"
        );
        press(&ctx, &mut world, egui::Key::X, 3.0);
        assert!(!world.resource::<ChordCapture>().active);
        assert_eq!(world.resource::<ChordCapture>().captured, None);
        assert!(
            world
                .get_resource::<crate::viewport::ViewportSettings>()
                .is_some(),
            "X ran its shortcut"
        );
    }

    #[test]
    fn binding_a_mac_app_chord_conflicts_on_mac_only() {
        let mut k = CommandKeymap::default();
        k.bind("view.toggle_grid", chord("Ctrl+Q")).unwrap();
        let mac_conflicts = conflicts_for_os(&k, crate::os_input::KeyOs::Mac);
        assert!(
            mac_conflicts
                .iter()
                .any(|c| c.command == "view.toggle_grid" && c.shadows.contains("Quit")),
            "expected macOS Quit conflict, got {mac_conflicts:?}"
        );
        let mac_lookup = lookup_for_os(&k, chord("Ctrl+Q"), crate::os_input::KeyOs::Mac);
        assert!(mac_lookup.conflict);
        assert!(
            mac_lookup.fixed.iter().any(|s| s.contains("Quit")),
            "{:?}",
            mac_lookup.fixed
        );
        let other_conflicts = conflicts_for_os(&k, crate::os_input::KeyOs::Other);
        assert!(
            !other_conflicts
                .iter()
                .any(|c| c.shadows.contains("macOS app shortcut")),
            "{other_conflicts:?}"
        );
    }

    fn mouse(text: &str) -> MouseChord {
        MouseChord::parse(text).unwrap()
    }

    #[test]
    fn mouse_entries_this_editor_does_not_know_are_written_back() {
        let text = r#"(format_version: 2, bindings: {}, mouse: {
            "later.command": "MouseBack",
            "wing:view.toggle_grid": "MouseForward",
            "outliner:view.toggle_grid": "Ctrl+MouseBack",
            "view.toggle_labels": "Ctrl+MouseBack",
            "view.toggle_realtime": "MouseLeft",
        })"#;
        let read = parse_keymap(text).unwrap();
        let kinds: Vec<&str> = read.problems.iter().map(KeymapProblem::kind).collect();
        assert_eq!(kinds, ["unknown_command", "bad_mouse", "unknown_command"]);
        assert_eq!(read.keymap.mouse.len(), 2, "one button in two scopes");
        let back = parse_keymap(&keymap_to_text(&read.keymap, &read.unknown)).unwrap();
        assert_eq!(back.keymap, read.keymap);
        assert_eq!(back.unknown, read.unknown);
        assert_eq!(
            back.unknown.mouse.keys().map(String::as_str).collect::<Vec<_>>(),
            ["later.command", "wing:view.toggle_grid"]
        );
    }

    #[test]
    fn a_mouse_shortcut_is_saved_and_kept_by_a_preset() {
        let dir = regia_test_utils::unique_temp_dir("keymap-mouse");
        let mut world = World::new();
        world.insert_resource(EditorConfigPaths::at(&dir));
        load_keymap(&mut world);
        assert!(!persist_keymap(&mut world), "nothing changed");
        world
            .resource_mut::<CommandKeymap>()
            .bind_mouse("view.toggle_grid", mouse("MouseBack"), ShortcutScope::Global)
            .unwrap();
        assert!(persist_keymap(&mut world), "a mouse shortcut alone is a change");
        assert!(!persist_keymap(&mut world));
        let path = world.resource::<EditorConfigPaths>().keymap_file().unwrap();
        let read = read_keymap_file(&path).unwrap().unwrap();
        assert_eq!(read.keymap.mouse, world.resource::<CommandKeymap>().mouse);

        save_preset(&mut world, "Mouse").unwrap();
        apply_preset(&mut world, "Default").unwrap();
        assert!(world.resource::<CommandKeymap>().mouse.is_empty());
        apply_preset(&mut world, "Mouse").unwrap();
        assert_eq!(world.resource::<CommandKeymap>().mouse, read.keymap.mouse);
        assert_eq!(KeymapStore::active_preset_in(&world).as_deref(), Some("Mouse"));
        world
            .resource_mut::<CommandKeymap>()
            .unbind_mouse("view.toggle_grid");
        assert_eq!(KeymapStore::active_preset_in(&world), None, "edited since");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The default of a command moved after the user bound it: the saved key still counts, and the
    /// new default shows only without one.
    #[test]
    fn a_saved_key_outlives_a_changed_default() {
        let read = parse_keymap(r#"(format_version: 1, bindings: { "edit.undo": "Alt+Z" })"#).unwrap();
        let mut changed = find("edit.undo").unwrap();
        changed.shortcut = "Ctrl+Backspace";
        assert_eq!(read.keymap.shortcut_of(&changed), "Alt+Z");
        assert_eq!(CommandKeymap::default().shortcut_of(&changed), "Ctrl+Backspace");
    }

    /// Recording a mouse shortcut through the palette's own handler: the recording press runs
    /// nothing, Escape clears, another key ends the recording.
    #[test]
    fn recording_a_mouse_shortcut_takes_the_button_and_escape_removes_it() {
        let ctx = egui::Context::default();
        let mut world = World::new();
        world.insert_resource(CommandKeymap::default());
        let start = |world: &mut World| {
            world.resource_mut::<CommandKeymap>().recording_mouse = Some("view.toggle_grid");
        };
        let click = |world: &mut World, button, pressed| {
            let raw = egui::RawInput {
                events: vec![egui::Event::PointerButton {
                    pos: egui::pos2(10.0, 10.0),
                    button,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            };
            ctx.run_ui(raw, |ui| {
                crate::command_palette::show(ui.ctx(), world, false);
            })
            .textures_delta
            .clear();
        };
        let bound = |world: &World| {
            world
                .resource::<CommandKeymap>()
                .mouse
                .get("view.toggle_grid")
                .copied()
        };
        let grid_ran = |world: &World| {
            world
                .get_resource::<crate::viewport::ViewportSettings>()
                .is_some()
        };

        start(&mut world);
        click(&mut world, egui::PointerButton::Middle, true);
        assert_eq!(bound(&world), None, "the middle button counts on its release");
        click(&mut world, egui::PointerButton::Middle, false);
        assert_eq!(bound(&world).unwrap().chord, mouse("MouseMiddle"));
        assert_eq!(world.resource::<CommandKeymap>().recording_mouse, None);
        assert!(!grid_ran(&world), "the recording click ran nothing");

        start(&mut world);
        press(&ctx, &mut world, egui::Key::K, 5.0);
        assert_eq!(world.resource::<CommandKeymap>().recording_mouse, None);
        assert!(bound(&world).is_some(), "another key changes nothing");

        start(&mut world);
        press(&ctx, &mut world, egui::Key::Escape, 6.0);
        assert_eq!(bound(&world), None);
        assert!(!grid_ran(&world));
    }
}
