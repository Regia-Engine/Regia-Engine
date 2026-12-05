// SPDX-License-Identifier: MPL-2.0
//! Review proof tests for spec 126.

const SPEC_126: &str = include_str!("../../../docs/specs/126-editor-localization.md");

#[test]
fn spec_126_requires_locale_name_for_editor_catalogs() {
    assert!(
        SPEC_126.contains("locale-name"),
        "spec 126 says the editor language picker and editor.get_language use each locale's self_name(), \
but it never requires the runtime self-name key `locale-name` in editor catalogs"
    );
}

#[test]
fn spec_126_reuses_runtime_locale_source_names() {
    assert!(
        !SPEC_126.contains("\"env\"") && !SPEC_126.contains("\"pref\"") && !SPEC_126.contains("\"default\""),
        "spec 126 invents editor-only startup-source spellings (`env`/`pref`/`default`) instead of reusing runtime locale_startup names (`environment`/`settings`/`project`)"
    );
}

#[test]
fn spec_126_covers_existing_editor_string_entry_points() {
    for entry_point in ["ComboBox::from_label", "named_drag_value", "warning_glyph"] {
        assert!(
            SPEC_126.contains(entry_point),
            "spec 126 claims every editor string path is covered, but it does not name existing `{entry_point}` sites"
        );
    }
}
