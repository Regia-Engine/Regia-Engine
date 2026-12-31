// SPDX-License-Identifier: MPL-2.0
//! The editor's graphics backend setting (ADR-16870): set by the user it is a pick the start-up
//! ladder never steps down from; unset it is automatic.

use regia_editor::editor_prefs::{
    EditorPreferences, GRAPHICS_BACKEND_PREF, PrefKind, PrefValue, find_pref, graphics_backend_choice,
};
use regia_render::startup_ladder::BackendChoice;

#[test]
fn a_set_backend_round_trips_to_a_user_pick_and_an_unset_one_to_auto() {
    let mut prefs = EditorPreferences::default();
    assert_eq!(graphics_backend_choice(&prefs), BackendChoice::Auto, "unset");

    let Some(PrefKind::Choice(names)) = find_pref(GRAPHICS_BACKEND_PREF).map(|def| def.kind) else {
        panic!("{GRAPHICS_BACKEND_PREF} is a choice preference");
    };
    assert_eq!(names.first(), Some(&"auto"));
    for name in &names[1..] {
        prefs
            .set(GRAPHICS_BACKEND_PREF, &PrefValue::Text((*name).to_owned()))
            .unwrap_or_else(|err| panic!("{name}: {err}"));
        let (read, diagnostics) =
            EditorPreferences::from_text(&prefs.to_text()).unwrap_or_else(|err| panic!("{name}: {err}"));
        assert_eq!(diagnostics, Vec::<String>::new(), "{name}");
        let choice = graphics_backend_choice(&read);
        assert!(
            matches!(choice, BackendChoice::UserPicked(_)),
            "{name}: {choice:?}"
        );
        assert_eq!(choice.name(), *name);
    }

    prefs
        .reset(GRAPHICS_BACKEND_PREF)
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(graphics_backend_choice(&prefs), BackendChoice::Auto, "reset");
}
