// SPDX-License-Identifier: MPL-2.0
//! Compiles a small AZERTY keymap through libxkbcommon and checks the table the Linux reader
//! builds from it. Skips with a message where libxkbcommon is not installed.

#![cfg(target_os = "linux")]

use regia_platform::keymap::{KeymapError, keymap_from_xkb_text};

/// Four keys of a French AZERTY layout in XKB text format v1, with the key types defined inline
/// so the test needs no XKB data directory. Keycodes are evdev codes + 8.
const AZERTY: &str = r#"
xkb_keymap {
    xkb_keycodes "test" {
        minimum = 8;
        maximum = 255;
        <AE01> = 10;
        <AD01> = 24;
        <AD11> = 34;
        <AC01> = 38;
        <BKSP> = 22;
        <CAPS> = 66;
    };
    xkb_types "test" {
        type "ONE_LEVEL" {
            modifiers = none;
            level_name[Level1] = "Any";
        };
        type "TWO_LEVEL" {
            modifiers = Shift;
            map[Shift] = Level2;
            level_name[Level1] = "Base";
            level_name[Level2] = "Shift";
        };
        type "ALPHABETIC" {
            modifiers = Shift + Lock;
            map[Shift] = Level2;
            map[Lock] = Level2;
            level_name[Level1] = "Base";
            level_name[Level2] = "Caps";
        };
    };
    xkb_compat "test" { };
    xkb_symbols "test" {
        name[Group1] = "French";
        key <AE01> { type = "TWO_LEVEL", [ ampersand, 1 ] };
        key <AD01> { type = "ALPHABETIC", [ a, A ] };
        key <AD11> { type = "TWO_LEVEL", [ dead_circumflex, dead_diaeresis ] };
        key <AC01> { type = "ALPHABETIC", [ q, Q ] };
        key <BKSP> { type = "ONE_LEVEL", [ BackSpace ] };
        key <CAPS> { type = "ONE_LEVEL", [ BackSpace ] };
    };
};
"#;

#[test]
fn an_azerty_xkb_keymap_reads_as_azerty() {
    let keymap = match keymap_from_xkb_text(AZERTY, 0) {
        Ok(keymap) => keymap,
        Err(KeymapError::LibraryMissing) => {
            eprintln!("skipped: libxkbcommon is not installed");
            return;
        }
        Err(error) => panic!("the test keymap did not compile: {error}"),
    };
    assert_eq!(keymap.name(), Some("French"));
    assert_eq!(keymap.physical_keys("a"), vec!["KeyQ"]);
    assert_eq!(keymap.physical_keys("q"), vec!["KeyA"]);
    assert_eq!(keymap.logical("KeyQ"), Some("a"));
    assert_eq!(keymap.logical("Digit1"), Some("&"));
    assert_eq!(keymap.logical("BracketLeft"), Some("Dead(Some('^'))"));
    assert_eq!(keymap.physical_keys("Backspace"), vec!["Backspace", "CapsLock"]);
    // Keys the keymap does not define are absent, not guessed.
    assert_eq!(keymap.logical("KeyW"), None);
}

#[test]
fn malformed_keymap_text_is_an_error() {
    match keymap_from_xkb_text("xkb_keymap { not a keymap", 0) {
        Err(KeymapError::LibraryMissing) => eprintln!("skipped: libxkbcommon is not installed"),
        other => assert_eq!(other.err(), Some(KeymapError::Compile)),
    }
    if let Err(error) = keymap_from_xkb_text("bad\0text", 0) {
        assert!(matches!(
            error,
            KeymapError::InteriorNul | KeymapError::LibraryMissing
        ));
    } else {
        panic!("text with a NUL byte compiled");
    }
}
