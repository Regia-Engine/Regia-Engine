// SPDX-License-Identifier: MPL-2.0
//! Physical positions stay independent of the active text-input layout.

use regia_input::{InputSource, KeyCode, KeyboardLayout};

#[test]
fn colemak_preset_maps_physical_keys() {
    let layout = KeyboardLayout::Colemak;
    for (label, physical) in [
        ("W", "KeyW"),
        ("A", "KeyA"),
        ("R", "KeyS"),
        ("S", "KeyD"),
        ("F", "KeyE"),
        ("N", "KeyJ"),
        (";", "KeyP"),
        ("O", "Semicolon"),
        ("K", "KeyN"),
    ] {
        assert_eq!(layout.physical_key(label), Some(KeyCode::new(physical)));
        assert_eq!(layout.key_label(&KeyCode::new(physical)), Some(label));
    }
    assert_eq!(
        layout.movement_keys(),
        InputSource::keys2d("KeyW", "KeyS", "KeyA", "KeyD")
    );
}

#[test]
fn azerty_preset_maps_physical_keys() {
    let layout = KeyboardLayout::Azerty;
    for (label, physical) in [
        ("Z", "KeyW"),
        ("Q", "KeyA"),
        ("S", "KeyS"),
        ("D", "KeyD"),
        ("A", "KeyQ"),
        ("W", "KeyZ"),
        ("M", "Semicolon"),
        (",", "KeyM"),
        (";", "Comma"),
        (":", "Period"),
        ("!", "Slash"),
    ] {
        assert_eq!(layout.physical_key(label), Some(KeyCode::new(physical)));
        assert_eq!(layout.key_label(&KeyCode::new(physical)), Some(label));
    }
    assert_eq!(
        layout.movement_keys(),
        InputSource::keys2d("KeyW", "KeyS", "KeyA", "KeyD")
    );
}

#[test]
fn presets_are_bijective_and_reject_ambiguous_or_unknown_labels() {
    use std::collections::BTreeSet;

    for layout in KeyboardLayout::ALL {
        let mut labels = BTreeSet::new();
        let mut codes = BTreeSet::new();
        assert_eq!(layout.keys().len(), 30);
        for (label, physical) in layout.keys() {
            assert!(labels.insert(label), "duplicate label in {layout:?}");
            assert!(codes.insert(physical), "duplicate physical code in {layout:?}");
            let key = KeyCode::new(physical);
            assert_eq!(layout.physical_key(label), Some(key.clone()));
            assert_eq!(
                layout.physical_key(&label.to_ascii_lowercase()),
                Some(key.clone())
            );
            assert_eq!(layout.key_label(&key), Some(label));
        }
        for invalid in [
            "",
            "KeyW",
            "Shift+F",
            "Backspace",
            "CapsLock",
            "1",
            "é",
            " F",
            "FF",
        ] {
            assert_eq!(layout.physical_key(invalid), None, "{layout:?}: {invalid:?}");
        }
        for physical in ["Space", "CapsLock", "Backspace", "Digit1", "Unknown", "keyw"] {
            assert_eq!(layout.key_label(&KeyCode::new(physical)), None);
        }
        assert_eq!(KeyboardLayout::parse(layout.name()), Some(layout));
        assert_eq!(
            KeyboardLayout::parse(&layout.name().to_ascii_uppercase()),
            Some(layout)
        );
    }
    for unknown in ["", " colemak", "colemak-dh", "azerty-belgian", "other"] {
        assert_eq!(KeyboardLayout::parse(unknown), None);
    }
}

#[test]
fn layout_bindings_follow_physical_events_and_leave_text_and_overrides_alone() {
    use std::time::Duration;

    use regia_app::prelude::*;
    use regia_core::math::Vec2;
    use regia_input::{
        ActionKind, Actions, Binding, GAMEPLAY_CONTEXT, InputConfig, InputOverrides, InputPlugin,
    };
    use regia_platform::{ButtonState, InputTimestamp, KeyboardInput};

    for (layout, forward_label, jump_label) in [
        (KeyboardLayout::Qwerty, "W", "E"),
        (KeyboardLayout::Colemak, "W", "F"),
        (KeyboardLayout::Azerty, "Z", "E"),
    ] {
        let mut config = InputConfig::new()
            .action("Move", ActionKind::Axis2D)
            .action("Jump", ActionKind::Button)
            .action("Custom", ActionKind::Button)
            .binding(Binding::new("Move", layout.movement_keys()))
            .binding(Binding::new(
                "Jump",
                InputSource::Key(layout.physical_key(jump_label).expect("label")),
            ))
            .binding(Binding::new("Custom", InputSource::key("Space")));
        let mut overrides = InputOverrides::default();
        overrides.set(
            GAMEPLAY_CONTEXT,
            "Custom",
            Binding::new("Custom", InputSource::key("KeyP")),
        );
        assert_eq!(config.merge_overrides(&overrides), 1);
        let saved = config.try_to_ron().expect("serialize physical bindings");
        assert!(
            !saved.contains(layout.name()),
            "no layout field in the binding format"
        );
        let config = InputConfig::from_ron(&saved).expect("round-trip physical bindings");
        let mut app = App::new();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f32(
            1.0 / 60.0,
        )));
        app.add_plugins(InputPlugin::new(config));
        let send = |app: &mut App, physical: &str, logical: &str, state| {
            app.world_mut().write_message(KeyboardInput {
                window: Entity::PLACEHOLDER,
                physical_key: physical.into(),
                logical_key: logical.into(),
                state,
                repeat: false,
                timestamp: InputTimestamp::ZERO,
            });
        };
        send(&mut app, "KeyW", forward_label, ButtonState::Pressed);
        send(&mut app, "KeyE", jump_label, ButtonState::Pressed);
        send(&mut app, "KeyP", "unrelated text", ButtonState::Pressed);
        app.update();
        let actions = app.world().resource::<Actions>();
        assert_eq!(actions.axis2d("Move"), Vec2::Y, "{layout:?}");
        assert!(actions.pressed("Jump"));
        assert!(
            actions.pressed("Custom"),
            "physical custom bindings remain physical"
        );

        // A release still matches its physical press after the OS text layout changes.
        send(&mut app, "KeyW", "different text", ButtonState::Released);
        send(&mut app, "KeyE", "different text", ButtonState::Released);
        send(&mut app, "KeyP", "different text", ButtonState::Released);
        app.update();
        let actions = app.world().resource::<Actions>();
        assert_eq!(actions.axis2d("Move"), Vec2::ZERO);
        assert!(!actions.pressed("Jump"));
        assert!(!actions.pressed("Custom"));

        // A logical label alone must never actuate the movement binding.
        send(&mut app, "KeyQ", forward_label, ButtonState::Pressed);
        app.update();
        assert_eq!(app.world().resource::<Actions>().axis2d("Move"), Vec2::ZERO);
    }
}

/// KI-AU-005 (ADR-10238): Colemak-DH, Belgian AZERTY and revised French AZERTY (AFNOR) presets,
/// from the xkeyboard-config symbol tables.
#[test]
fn colemak_dh_belgian_and_afnor_presets_map_physical_keys() {
    for (layout, rows) in [
        (
            KeyboardLayout::ColemakDh,
            &[
                ("B", "KeyT"),
                ("G", "KeyG"),
                ("M", "KeyH"),
                ("X", "KeyZ"),
                ("C", "KeyX"),
                ("D", "KeyC"),
                ("V", "KeyV"),
                ("Z", "KeyB"),
                ("K", "KeyN"),
                ("H", "KeyM"),
                ("O", "Semicolon"),
                ("R", "KeyS"),
            ][..],
        ),
        (
            KeyboardLayout::AzertyBelgian,
            &[
                ("A", "KeyQ"),
                ("Z", "KeyW"),
                ("Q", "KeyA"),
                ("M", "Semicolon"),
                ("W", "KeyZ"),
                (",", "KeyM"),
                (";", "Comma"),
                (":", "Period"),
                ("=", "Slash"),
            ][..],
        ),
        (
            KeyboardLayout::AzertyAfnor,
            &[
                ("A", "KeyQ"),
                ("Z", "KeyW"),
                ("Q", "KeyA"),
                ("M", "Semicolon"),
                ("W", "KeyZ"),
                (".", "KeyM"),
                (",", "Comma"),
                (":", "Period"),
                (";", "Slash"),
            ][..],
        ),
    ] {
        for &(label, physical) in rows {
            assert_eq!(
                layout.physical_key(label),
                Some(KeyCode::new(physical)),
                "{layout:?} {label}"
            );
            assert_eq!(layout.key_label(&KeyCode::new(physical)), Some(label));
        }
        assert_eq!(
            layout.movement_keys(),
            InputSource::keys2d("KeyW", "KeyS", "KeyA", "KeyD"),
            "movement stays positional"
        );
        assert_eq!(KeyboardLayout::parse(layout.name()), Some(layout));
    }
    assert_eq!(
        KeyboardLayout::ALL.map(KeyboardLayout::name),
        [
            "qwerty",
            "colemak",
            "azerty",
            "colemak_dh",
            "azerty_be",
            "azerty_afnor"
        ]
    );
}

/// KI-AU-005 (ADR-10238): the printable keys beyond the 30-key letter block: the number row
/// (digits on every preset), the punctuation keys and the ISO key, with each layout's labels.
#[test]
fn extended_keys_cover_the_number_row_and_punctuation() {
    use std::collections::BTreeSet;

    for layout in KeyboardLayout::ALL {
        let block: BTreeSet<&str> = layout.keys().map(|(_, p)| p).collect();
        let mut codes = BTreeSet::new();
        for (label, physical) in layout.extended_keys() {
            assert!(
                !block.contains(physical),
                "{layout:?}: {physical} is in the letter block"
            );
            assert!(codes.insert(physical), "{layout:?}: {physical} twice");
            assert!(!label.is_empty());
            let key = KeyCode::new(physical);
            assert_eq!(layout.extended_key_label(&key), Some(label), "{layout:?}");
            // A label resolves to this key unless the letter block or an earlier key has it.
            let resolved = layout.extended_physical_key(label).expect("label resolves");
            assert_eq!(layout.extended_key_label(&resolved), Some(label));
        }
        for (n, digit) in ["1", "2", "3", "4", "5", "6", "7", "8", "9", "0"]
            .iter()
            .enumerate()
        {
            let code = if n == 9 {
                "Digit0".to_string()
            } else {
                format!("Digit{}", n + 1)
            };
            assert_eq!(
                layout.extended_physical_key(digit),
                Some(KeyCode::new(&code)),
                "{layout:?}: {digit}"
            );
        }
        // The letter block resolves through the extended lookups too.
        for (label, physical) in layout.keys() {
            assert_eq!(layout.extended_physical_key(label), Some(KeyCode::new(physical)));
            assert_eq!(layout.extended_key_label(&KeyCode::new(physical)), Some(label));
        }
        for physical in ["Space", "CapsLock", "Backspace", "ShiftLeft", "F1", "Unknown"] {
            assert_eq!(layout.extended_key_label(&KeyCode::new(physical)), None);
        }
        assert_eq!(layout.extended_physical_key("Shift+F"), None);
        assert_eq!(layout.extended_physical_key(""), None);
    }
    let label = |layout: KeyboardLayout, physical: &str| layout.extended_key_label(&KeyCode::new(physical));
    assert_eq!(label(KeyboardLayout::Qwerty, "Backquote"), Some("`"));
    assert_eq!(label(KeyboardLayout::Qwerty, "Quote"), Some("'"));
    assert_eq!(
        label(KeyboardLayout::Qwerty, "IntlBackslash"),
        None,
        "no ISO key on US QWERTY"
    );
    assert_eq!(label(KeyboardLayout::Azerty, "Backquote"), Some("²"));
    assert_eq!(label(KeyboardLayout::Azerty, "Minus"), Some(")"));
    assert_eq!(label(KeyboardLayout::Azerty, "Quote"), Some("ù"));
    assert_eq!(label(KeyboardLayout::AzertyBelgian, "Equal"), Some("-"));
    assert_eq!(label(KeyboardLayout::AzertyBelgian, "Backslash"), Some("µ"));
    assert_eq!(label(KeyboardLayout::AzertyAfnor, "Backquote"), Some("@"));
    assert_eq!(label(KeyboardLayout::AzertyAfnor, "BracketLeft"), Some("-"));
    assert_eq!(label(KeyboardLayout::AzertyAfnor, "Quote"), Some("/"));
    assert_eq!(label(KeyboardLayout::ColemakDh, "IntlBackslash"), Some("Z"));
    assert_eq!(
        KeyboardLayout::ColemakDh.extended_physical_key("z"),
        Some(KeyCode::new("KeyB")),
        "a label on two keys resolves to the letter block's"
    );
    assert_eq!(
        KeyboardLayout::AzertyAfnor.extended_physical_key("+"),
        Some(KeyCode::new("BracketRight"))
    );
}

/// `book/COVERAGE.md` records the ADR-10238 layout presets (`colemak_dh`, `azerty_be`,
/// `azerty_afnor`) alongside `extended_keys`, `by_kind.triangle`, and the bidi delete jump in an
/// appended row (ADR-10238, ADR-13967).
#[test]
fn coverage_index_names_the_adr_10238_layouts() {
    let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = manifest
        .parent()
        .and_then(|dir| dir.parent())
        .expect("workspace root");
    let coverage = std::fs::read_to_string(root.join("book/COVERAGE.md")).expect("read book/COVERAGE.md");
    let required = [
        "colemak_dh",
        "azerty_be",
        "azerty_afnor",
        "ADR-10238",
        "extended_keys",
        "by_kind.triangle",
        "delete_jumps_at_bidi_boundary",
    ];
    let missing: Vec<&str> = required
        .into_iter()
        .filter(|token| !coverage.contains(token))
        .collect();
    assert!(
        missing.is_empty(),
        "book/COVERAGE.md has no ADR-10238 row; missing {missing:?}"
    );
    let row = coverage
        .lines()
        .find(|line| line.starts_with('|') && line.contains("ADR-10238"))
        .expect("book/COVERAGE.md must have a table row naming ADR-10238");
    let row_missing: Vec<&str> = required
        .into_iter()
        .filter(|token| !row.contains(token))
        .collect();
    assert!(
        row_missing.is_empty(),
        "ADR-10238 row in book/COVERAGE.md is missing {row_missing:?}"
    );
}

/// Extract the trimmed body of a `## <heading>` section from a markdown release fragment.
fn markdown_section<'a>(doc: &'a str, heading: &str) -> &'a str {
    let needle = format!("## {heading}");
    let start = doc
        .find(&needle)
        .unwrap_or_else(|| panic!("missing heading `{needle}`"))
        + needle.len();
    let rest = &doc[start..];
    let end = rest.find("\n## ").unwrap_or(rest.len());
    rest[..end].trim()
}

/// The ADR-10238 follow-up release fragment keeps `- None.` across its sections so release-notes
/// generation emits no duplicate or non-product bullets (ADR-13967).
#[test]
fn adr_10238_followup_release_fragment_has_none_sections() {
    let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = manifest
        .parent()
        .and_then(|dir| dir.parent())
        .expect("workspace root");
    let path = root.join("docs/releases/v0.1.28-v08-ki-ui-text-input-review-g.md");
    let fragment = std::fs::read_to_string(&path).expect("read release fragment");
    for heading in ["New", "Changed", "Fixed", "Upgrade", "Known issues"] {
        let body = markdown_section(&fragment, heading);
        assert_eq!(
            body, "- None.",
            "section `## {heading}` must be `- None.`, got:\n{body}"
        );
    }
}
