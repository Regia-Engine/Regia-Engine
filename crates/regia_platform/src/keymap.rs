// SPDX-License-Identifier: MPL-2.0
//! The active OS keyboard layout as a table from physical key to the unmodified logical key
//! (ADR-14602).
//!
//! [`read_os_keymap`] asks the OS which character or named key each physical key produces with
//! no modifier held, in the active layout group: xkbcommon on Linux (the X11 server's layout
//! names, else the configured defaults), `ToUnicodeEx` on Windows, `UCKeyTranslate` on macOS and
//! `KeyCharacterMap` on Android. iOS and the web have no query and return `None`; callers fall
//! back to a preset. The strings use the same spelling as [`crate::KeyboardInput`]:
//! physical keys are W3C `code` names (`"KeyQ"`), logical keys are the produced text (`"a"`), a
//! named key (`"Backspace"`, `"Shift"`) or a dead key (`"Dead(Some('^'))"`).
//!
//! The table covers the keys whose meaning a layout changes: the letter and number rows, their
//! punctuation, the ISO key, Space, Tab, Enter, Escape, Backspace, Caps Lock and the left/right
//! Shift, left Control and left Alt (a remapped Caps Lock that sends Backspace appears as
//! `CapsLock -> Backspace`).

/// One physical key and the logical key the OS layout gives it with no modifier held.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct KeymapEntry {
    physical: String,
    logical: String,
}

impl KeymapEntry {
    /// An entry: `physical` as a W3C code name (`"KeyQ"`), `logical` as text, a named key or a
    /// dead key in [`crate::KeyboardInput::logical_key`] spelling.
    pub fn new(physical: impl Into<String>, logical: impl Into<String>) -> Self {
        Self {
            physical: physical.into(),
            logical: logical.into(),
        }
    }

    /// The physical key (`"KeyQ"`).
    pub fn physical(&self) -> &str {
        &self.physical
    }

    /// The unmodified logical key (`"a"`, `"Backspace"`, `"Dead(Some('^'))"`).
    pub fn logical(&self) -> &str {
        &self.logical
    }

    /// The text to print for this key in a prompt: the logical key with a dead key shown as its
    /// accent ([`key_label`]).
    pub fn label(&self) -> String {
        key_label(&self.logical)
    }
}

/// The active layout's physical-to-logical table and its display name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OsKeymap {
    name: Option<String>,
    entries: Vec<KeymapEntry>,
}

impl OsKeymap {
    /// A keymap from its entries. A later entry for the same physical key replaces the earlier
    /// one.
    pub fn new(name: Option<String>, entries: Vec<KeymapEntry>) -> Self {
        let mut keymap = Self {
            name,
            entries: Vec::new(),
        };
        for entry in entries {
            keymap.set_logical(entry.physical, entry.logical);
        }
        keymap
    }

    /// The layout's display name from the OS (`"French"`, `"German"`), when it reports one.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Every entry, in the order the keys were added.
    pub fn entries(&self) -> &[KeymapEntry] {
        &self.entries
    }

    /// The unmodified logical key of `physical`, or `None` when the table has no entry for it.
    pub fn logical(&self, physical: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|entry| entry.physical == physical)
            .map(|entry| entry.logical.as_str())
    }

    /// Every physical key whose unmodified logical key is `logical`, in table order. The match
    /// ignores case (`"A"` finds the key that types `a`) and also accepts a dead key's accent
    /// (`"^"` finds `Dead(Some('^'))`). Empty when no key produces it.
    pub fn physical_keys(&self, logical: &str) -> Vec<&str> {
        self.entries
            .iter()
            .filter(|entry| logical_matches(&entry.logical, logical))
            .map(|entry| entry.physical.as_str())
            .collect()
    }

    /// Sets the logical key of `physical`, adding the entry when it is missing. Returns whether
    /// the table changed.
    pub fn set_logical(&mut self, physical: impl Into<String>, logical: impl Into<String>) -> bool {
        let physical = physical.into();
        let logical = logical.into();
        match self.entries.iter_mut().find(|entry| entry.physical == physical) {
            Some(entry) if entry.logical == logical => false,
            Some(entry) => {
                entry.logical = logical;
                true
            }
            None => {
                self.entries.push(KeymapEntry { physical, logical });
                true
            }
        }
    }
}

/// Whether the logical key `have` answers a query for `want`: equal ignoring case, `want` is
/// the accent of the dead key `have`, or both are dead keys with the same accent.
fn logical_matches(have: &str, want: &str) -> bool {
    if have == want || have.to_lowercase() == want.to_lowercase() {
        return true;
    }
    dead_accent(have).is_some_and(|accent| accent.to_string() == want || dead_accent(want) == Some(accent))
}

/// The accent of a dead key spelled `Dead(Some('^'))`, else `None` (also for `Dead(None)`, a dead
/// key whose accent the OS did not report). The character is in Rust `Debug` spelling, as
/// [`crate::KeyboardInput::logical_key`] writes it: an apostrophe is `'\''` and a combining mark
/// is `'\u{302}'`. A combining mark (Android reports dead keys as one) is returned as its spacing
/// accent ([`spacing_accent`]), so every platform labels the same key alike.
fn dead_accent(logical: &str) -> Option<char> {
    let inner = logical.strip_prefix("Dead(Some('")?.strip_suffix("'))")?;
    let accent = match inner.strip_prefix('\\') {
        Some(escaped) => unescape_debug_char(escaped)?,
        None => {
            let mut chars = inner.chars();
            let accent = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            accent
        }
    };
    Some(spacing_accent(accent))
}

/// The character of a `char` `Debug` escape after its backslash: `'`, `\`, `"`, `n`, `r`, `t`,
/// `0` or `u{hex}`.
fn unescape_debug_char(escaped: &str) -> Option<char> {
    match escaped {
        "'" => Some('\''),
        "\\" => Some('\\'),
        "\"" => Some('"'),
        "n" => Some('\n'),
        "r" => Some('\r'),
        "t" => Some('\t'),
        "0" => Some('\0'),
        _ => {
            let hex = escaped.strip_prefix("u{")?.strip_suffix('}')?;
            char::from_u32(u32::from_str_radix(hex, 16).ok()?)
        }
    }
}

/// The spacing accent for a combining mark (Unicode's spacing clones of U+0300..U+0327), so a
/// dead key reported as a combining mark reads the same as one reported as its accent. Any other
/// character is returned unchanged.
pub(crate) fn spacing_accent(mark: char) -> char {
    match mark {
        '\u{300}' => '`',
        '\u{301}' => '´',
        '\u{302}' => '^',
        '\u{303}' => '~',
        '\u{304}' => '¯',
        '\u{306}' => '˘',
        '\u{307}' => '˙',
        '\u{308}' => '¨',
        '\u{30A}' => '˚',
        '\u{30B}' => '˝',
        '\u{30C}' => 'ˇ',
        '\u{327}' => '¸',
        other => other,
    }
}

/// The text to print for a logical key: dead keys as their accent (`Dead(Some('^'))` -> `^`),
/// everything else unchanged.
pub fn key_label(logical: &str) -> String {
    match dead_accent(logical) {
        Some(accent) => accent.to_string(),
        None => logical.to_owned(),
    }
}

/// The dead-key spelling [`crate::KeyboardInput::logical_key`] uses for `accent`.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "android", target_os = "macos", windows)),
    allow(dead_code)
)]
pub(crate) fn dead_key(accent: char) -> String {
    format!("Dead({:?})", Some(accent))
}

/// The logical key for the text a layout produces: control characters become the named keys
/// they stand for (`"\r"` -> `Enter`, `"\u{8}"` -> `Backspace`), a space becomes `Space`, and
/// empty text or any other control character gives `None`.
// Unused where every reader is a stub (iOS, the web).
#[cfg_attr(
    not(any(target_os = "linux", target_os = "android", target_os = "macos", windows)),
    allow(dead_code)
)]
pub(crate) fn logical_from_text(text: &str) -> Option<String> {
    let named = match text {
        "\r" | "\n" => "Enter",
        "\t" => "Tab",
        "\u{8}" | "\u{7f}" => "Backspace",
        "\u{1b}" => "Escape",
        " " => "Space",
        _ => {
            if text.is_empty() || text.chars().any(char::is_control) {
                return None;
            }
            return Some(text.to_owned());
        }
    };
    Some(named.to_owned())
}

/// One key of the table: its W3C code name and its native code on each OS.
// Each OS reads its own column.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct KeyRow {
    /// The W3C `code` name (`"KeyQ"`).
    pub(crate) code: &'static str,
    /// The PC set-1 scan code; on Linux also the evdev code (the xkb keycode is this plus 8).
    pub(crate) scancode: u16,
    /// The macOS virtual key code (`kVK_*`).
    pub(crate) mac: u16,
    /// The Android key code (`KEYCODE_*`); `-1` when Android has none.
    pub(crate) android: i32,
    /// The named key the key keeps when the OS reports no text for it (modifiers on macOS and
    /// Android, which have no text).
    pub(crate) named: Option<&'static str>,
}

const fn row(code: &'static str, scancode: u16, mac: u16, android: i32) -> KeyRow {
    KeyRow {
        code,
        scancode,
        mac,
        android,
        named: None,
    }
}

const fn named(code: &'static str, scancode: u16, mac: u16, android: i32, name: &'static str) -> KeyRow {
    KeyRow {
        code,
        scancode,
        mac,
        android,
        named: Some(name),
    }
}

/// The keys every reader fills. Scan codes: Microsoft "Keyboard Scan Code Specification" set 1
/// (equal to the Linux evdev codes for these keys); macOS codes: `kVK_*` in HIToolbox
/// `Events.h`; Android codes: `android.view.KeyEvent` `KEYCODE_*`.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "android", target_os = "macos", windows)),
    allow(dead_code)
)]
pub(crate) const KEY_ROWS: &[KeyRow] = &[
    named("Escape", 0x01, 0x35, 111, "Escape"),
    row("Digit1", 0x02, 0x12, 8),
    row("Digit2", 0x03, 0x13, 9),
    row("Digit3", 0x04, 0x14, 10),
    row("Digit4", 0x05, 0x15, 11),
    row("Digit5", 0x06, 0x17, 12),
    row("Digit6", 0x07, 0x16, 13),
    row("Digit7", 0x08, 0x1A, 14),
    row("Digit8", 0x09, 0x1C, 15),
    row("Digit9", 0x0A, 0x19, 16),
    row("Digit0", 0x0B, 0x1D, 7),
    row("Minus", 0x0C, 0x1B, 69),
    row("Equal", 0x0D, 0x18, 70),
    named("Backspace", 0x0E, 0x33, 67, "Backspace"),
    named("Tab", 0x0F, 0x30, 61, "Tab"),
    row("KeyQ", 0x10, 0x0C, 45),
    row("KeyW", 0x11, 0x0D, 51),
    row("KeyE", 0x12, 0x0E, 33),
    row("KeyR", 0x13, 0x0F, 46),
    row("KeyT", 0x14, 0x11, 48),
    row("KeyY", 0x15, 0x10, 53),
    row("KeyU", 0x16, 0x20, 49),
    row("KeyI", 0x17, 0x22, 37),
    row("KeyO", 0x18, 0x1F, 43),
    row("KeyP", 0x19, 0x23, 44),
    row("BracketLeft", 0x1A, 0x21, 71),
    row("BracketRight", 0x1B, 0x1E, 72),
    named("Enter", 0x1C, 0x24, 66, "Enter"),
    named("ControlLeft", 0x1D, 0x3B, 113, "Control"),
    row("KeyA", 0x1E, 0x00, 29),
    row("KeyS", 0x1F, 0x01, 47),
    row("KeyD", 0x20, 0x02, 32),
    row("KeyF", 0x21, 0x03, 34),
    row("KeyG", 0x22, 0x05, 35),
    row("KeyH", 0x23, 0x04, 36),
    row("KeyJ", 0x24, 0x26, 38),
    row("KeyK", 0x25, 0x28, 39),
    row("KeyL", 0x26, 0x25, 40),
    row("Semicolon", 0x27, 0x29, 74),
    row("Quote", 0x28, 0x27, 75),
    row("Backquote", 0x29, 0x32, 68),
    named("ShiftLeft", 0x2A, 0x38, 59, "Shift"),
    row("Backslash", 0x2B, 0x2A, 73),
    row("KeyZ", 0x2C, 0x06, 54),
    row("KeyX", 0x2D, 0x07, 52),
    row("KeyC", 0x2E, 0x08, 31),
    row("KeyV", 0x2F, 0x09, 50),
    row("KeyB", 0x30, 0x0B, 30),
    row("KeyN", 0x31, 0x2D, 42),
    row("KeyM", 0x32, 0x2E, 41),
    row("Comma", 0x33, 0x2B, 55),
    row("Period", 0x34, 0x2F, 56),
    row("Slash", 0x35, 0x2C, 76),
    named("ShiftRight", 0x36, 0x3C, 60, "Shift"),
    named("AltLeft", 0x38, 0x3A, 57, "Alt"),
    named("Space", 0x39, 0x31, 62, "Space"),
    named("CapsLock", 0x3A, 0x39, 115, "CapsLock"),
    row("IntlBackslash", 0x56, 0x0A, -1),
];

/// The active OS keyboard layout as a physical-to-logical table, or `None` where the OS has no
/// query (iOS, the web), the query failed, or (Linux) neither the X server nor the XKB
/// configuration names a layout. Reads the OS each call; call it on start-up and when a window
/// gains focus, not per frame. On macOS call it from the main thread.
pub fn read_os_keymap() -> Option<OsKeymap> {
    let _span = tracing::debug_span!("read_os_keymap").entered();
    crate::platform::read_keymap()
}

/// The display name of the active OS keyboard layout (`"French"`), or `None` where
/// [`read_os_keymap`] has no keymap or the OS gives no name.
pub fn keyboard_layout_name() -> Option<String> {
    crate::platform::keymap_name()
}

/// Why [`keymap_from_xkb_text`] built no keymap.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KeymapError {
    /// libxkbcommon is not installed (`libxkbcommon.so.0` did not load).
    #[error("libxkbcommon is not available")]
    LibraryMissing,
    /// The text has an interior NUL byte.
    #[error("keymap text contains a NUL byte")]
    InteriorNul,
    /// libxkbcommon rejected the keymap text.
    #[error("libxkbcommon could not compile the keymap")]
    Compile,
}

/// Builds the table from an XKB keymap in text format v1 (`xkbcomp` output), for layout group
/// `layout` (0 = first; past the last group reads the first). Lets a test or tool fix a layout
/// without the system's XKB configuration.
#[cfg(target_os = "linux")]
pub fn keymap_from_xkb_text(text: &str, layout: u32) -> Result<OsKeymap, KeymapError> {
    crate::platform::keymap_from_xkb_text(text, layout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn physical_keys_returns_every_alias_ignoring_case() {
        let keymap = OsKeymap::new(
            None,
            vec![
                KeymapEntry::new("Backspace", "Backspace"),
                KeymapEntry::new("KeyQ", "a"),
                KeymapEntry::new("CapsLock", "Backspace"),
            ],
        );
        assert_eq!(keymap.physical_keys("backspace"), ["Backspace", "CapsLock"]);
        assert_eq!(keymap.physical_keys("A"), ["KeyQ"]);
        assert!(keymap.physical_keys("z").is_empty());
    }

    #[test]
    fn dead_keys_match_their_accent_and_label_as_it() {
        let keymap = OsKeymap::new(None, vec![KeymapEntry::new("BracketLeft", dead_key('^'))]);
        assert_eq!(keymap.logical("BracketLeft"), Some("Dead(Some('^'))"));
        assert_eq!(keymap.physical_keys("^"), ["BracketLeft"]);
        assert_eq!(keymap.entries()[0].label(), "^");
        assert_eq!(key_label("Dead(Some('´'))"), "´");
        assert_eq!(key_label("Dead(None)"), "Dead(None)");
    }

    #[test]
    fn dead_keys_in_debug_escapes_label_as_their_accent() {
        // The spelling `KeyboardInput::logical_key` gets from a `char` `Debug` escape: an
        // apostrophe dead key (US-International) and a combining mark (winit on Android).
        assert_eq!(dead_key('\''), "Dead(Some('\\''))");
        assert_eq!(key_label(&dead_key('\'')), "'");
        assert_eq!(key_label(&format!("Dead({:?})", Some('\u{302}'))), "^");
        assert_eq!(key_label(&format!("Dead({:?})", Some('\u{308}'))), "¨");
        assert_eq!(key_label("Dead(Some('\\\\'))"), "\\");
        assert_eq!(key_label("Dead(Some('\\u{zz}'))"), "Dead(Some('\\u{zz}'))");
        assert_eq!(key_label("Dead(Some('\\q'))"), "Dead(Some('\\q'))");

        let keymap = OsKeymap::new(
            None,
            vec![
                KeymapEntry::new("Quote", dead_key('\'')),
                KeymapEntry::new("BracketLeft", format!("Dead({:?})", Some('\u{302}'))),
            ],
        );
        assert_eq!(keymap.physical_keys("'"), ["Quote"]);
        assert_eq!(keymap.physical_keys("^"), ["BracketLeft"]);
        // The same dead key reported as its accent finds the combining-mark spelling.
        assert_eq!(keymap.physical_keys(&dead_key('^')), ["BracketLeft"]);
    }

    #[test]
    fn set_logical_reports_changes_and_later_entries_win() {
        let mut keymap = OsKeymap::new(
            None,
            vec![KeymapEntry::new("KeyQ", "q"), KeymapEntry::new("KeyQ", "a")],
        );
        assert_eq!(keymap.entries().len(), 1);
        assert_eq!(keymap.logical("KeyQ"), Some("a"));
        assert!(!keymap.set_logical("KeyQ", "a"));
        assert!(keymap.set_logical("KeyQ", "q"));
        assert!(keymap.set_logical("KeyW", "z"));
        assert_eq!(keymap.entries().len(), 2);
    }

    #[test]
    fn control_text_maps_to_named_keys() {
        assert_eq!(logical_from_text("\r").as_deref(), Some("Enter"));
        assert_eq!(logical_from_text("\u{8}").as_deref(), Some("Backspace"));
        assert_eq!(logical_from_text("\t").as_deref(), Some("Tab"));
        assert_eq!(logical_from_text("\u{1b}").as_deref(), Some("Escape"));
        assert_eq!(logical_from_text(" ").as_deref(), Some("Space"));
        assert_eq!(logical_from_text("é").as_deref(), Some("é"));
        assert_eq!(logical_from_text(""), None);
        assert_eq!(logical_from_text("\u{1}"), None);
    }

    #[test]
    fn key_rows_are_unique() {
        let mut codes: Vec<_> = KEY_ROWS.iter().map(|row| row.code).collect();
        let mut scancodes: Vec<_> = KEY_ROWS.iter().map(|row| row.scancode).collect();
        let mut macs: Vec<_> = KEY_ROWS.iter().map(|row| row.mac).collect();
        let mut androids: Vec<_> = KEY_ROWS
            .iter()
            .map(|row| row.android)
            .filter(|&code| code >= 0)
            .collect();
        let count = codes.len();
        codes.sort_unstable();
        codes.dedup();
        scancodes.sort_unstable();
        scancodes.dedup();
        macs.sort_unstable();
        macs.dedup();
        let android_count = androids.len();
        androids.sort_unstable();
        androids.dedup();
        assert_eq!(codes.len(), count);
        assert_eq!(scancodes.len(), count);
        assert_eq!(macs.len(), count);
        assert_eq!(androids.len(), android_count);
    }
}
