// SPDX-License-Identifier: MPL-2.0
//! Reads the keymap of the machine the test runs on through the platform reader. A machine with
//! no readable keymap (no display server, a thread the OS refuses, a headless CI runner) returns
//! `None`, which passes; a keymap that is returned must be well formed.

use std::collections::BTreeSet;

use regia_platform::keymap::{keyboard_layout_name, read_os_keymap};

#[test]
fn the_live_os_keymap_is_well_formed() {
    let Some(keymap) = read_os_keymap() else {
        eprintln!("no OS keymap readable here; the reader returned None");
        return;
    };
    let entries = keymap.entries();
    assert!(!entries.is_empty(), "a keymap that is returned has keys");
    let mut seen = BTreeSet::new();
    for entry in entries {
        assert!(
            !entry.physical().is_empty() && entry.physical().chars().all(|c| c.is_ascii_alphanumeric()),
            "physical names are W3C codes: {:?}",
            entry.physical()
        );
        assert!(
            seen.insert(entry.physical()),
            "{} appears twice",
            entry.physical()
        );
        assert!(
            !entry.logical().is_empty(),
            "{} has an empty logical key",
            entry.physical()
        );
        assert!(
            !entry.label().is_empty(),
            "{} has an empty label",
            entry.physical()
        );
        assert_eq!(keymap.logical(entry.physical()), Some(entry.logical()));
        assert!(
            keymap.physical_keys(entry.logical()).contains(&entry.physical()),
            "{} is not among the keys that type {:?}",
            entry.physical(),
            entry.logical()
        );
    }
    assert!(
        keymap.logical("KeyA").is_some(),
        "every layout puts a character on KeyA"
    );
    if let Some(name) = keyboard_layout_name() {
        assert!(!name.is_empty(), "a layout name that is returned is not empty");
    }
}
