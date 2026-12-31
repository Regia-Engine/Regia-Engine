// SPDX-License-Identifier: MPL-2.0
//! The resolver: which control a call is shown on, and what its caption may say.

use serde_json::json;

use super::*;

/// A text no menu, panel or control contains.
const CANARY: &str = "zq7canary";

#[test]
fn the_table_is_sorted_so_every_row_is_found() {
    for pair in routes().windows(2) {
        assert!(pair[0].0 < pair[1].0, "{} before {}", pair[0].0, pair[1].0);
    }
    for (method, declared) in routes() {
        assert_eq!(route(method), Some(declared), "{method}");
    }
}

#[test]
fn a_menu_command_is_walked_through_its_menu() {
    let shown = resolve("editor.save_level", &json!({}));
    assert_eq!(shown.route, ["menu:File", "file.save_level"]);
    assert_eq!(shown.what.as_deref(), Some("File: Save level"));
}

#[test]
fn a_call_names_the_keys_that_do_the_same() {
    use crate::command_palette::KeyChord;
    let mut keymap = CommandKeymap::default();
    let keys = |method: &str, params: Value, keymap: &CommandKeymap| keys_of(method, &params, keymap);
    let host = |text: &str| Some(crate::os_input::host_shortcut(text));
    let none = json!({});
    assert_eq!(keys("editor.undo", none.clone(), &keymap), host("Ctrl+Z"));
    assert_eq!(keys("editor.save_level", none.clone(), &keymap), host("Ctrl+S"));
    let rotate = json!({ "run": "gizmo.rotate" });
    assert_eq!(keys("editor.command", rotate.clone(), &keymap), host("E"));
    // "Save as" has no key of its own.
    assert_eq!(
        keys("editor.save_level", json!({ "path": "scenes/b.ron" }), &keymap),
        None
    );
    assert_eq!(keys("editor.set_property", none, &keymap), None);
    // The user's own shortcut is the one shown.
    let chord = KeyChord::parse("Ctrl+Alt+R").expect("a chord");
    keymap.bind("gizmo.rotate", chord).expect("bound");
    assert_eq!(keys("editor.command", rotate, &keymap), host(&chord.label()));
}

#[test]
fn every_method_with_keys_names_a_command() {
    for (method, command) in METHOD_COMMANDS {
        assert!(route(method).is_some(), "{method}");
        assert!(crate::command_palette::find(command).is_some(), "{command}");
    }
}

#[test]
fn a_panel_call_goes_through_the_panels_row_tab_and_body() {
    let shown = resolve("editor.set_property", &json!({ "component": "Transform" }));
    assert_eq!(
        shown.route,
        [
            "menu:View",
            "menu:Panels",
            "row:inspector",
            "tab:inspector",
            "panel:inspector"
        ]
    );
}

#[test]
fn a_window_call_goes_through_the_action_that_opens_the_window() {
    let shown = resolve("editor.new_level", &json!({}));
    let opener = shown.route.iter().position(|id| id == "file.new_level");
    let body = shown.route.iter().position(|id| id == "window:file.new_level");
    assert_eq!(shown.route.first().map(String::as_str), Some("menu:File"));
    assert!(opener.is_some() && opener < body, "{:?}", shown.route);
}

#[test]
fn a_menu_items_parameters_pick_the_item() {
    let item = MENU_ITEMS
        .iter()
        .find(|item| item.action.id == "create.shape")
        .expect("Create ▸ Shape");
    let row = item_parts(item).1;
    let by_path = resolve("editor.menu_invoke", &json!({ "path": item.path() }));
    let by_command = resolve(item.method, &item.params);
    for shown in [by_path, by_command] {
        assert_eq!(
            shown.route,
            ["menu:Create", "menu:Shape", &format!("create.shape/{row}")]
        );
    }
}

#[test]
fn opening_one_panel_is_its_panels_row() {
    let shown = resolve("editor.layout_apply", &json!({ "open": "terrain" }));
    assert_eq!(shown.route, panel_route("terrain"));
}

#[test]
fn a_call_no_control_performs_is_a_captioned_background_step() {
    let shown = resolve("editor.delete_referrers", &json!({ "asset": CANARY }));
    assert!(shown.route.is_empty());
    assert_eq!(shown.what.as_deref(), Some("Reads the delete referrers"));
    assert_eq!(
        resolve("game.unknown_method", &json!({})),
        Shown::default(),
        "a method the table does not know is named as it is"
    );
}

#[test]
fn stopping_a_job_is_shown_on_the_status_bar_whatever_the_job() {
    for params in [json!({}), json!({ "job": 3 })] {
        assert_eq!(resolve("editor.cancel_job", &params).route, ["status.job_cancel"]);
    }
}

#[test]
fn a_command_only_the_palette_has_is_a_background_step() {
    for params in [json!({ "query": "save" }), json!({ "run": CANARY })] {
        let shown = resolve("editor.command", &params);
        assert!(shown.route.is_empty());
        assert_eq!(shown.what.as_deref(), Some("Lists or runs a palette command"));
    }
}

#[test]
fn the_parameters_choose_between_a_methods_controls_and_a_tie_chooses_none() {
    const DELETE: &[&str] = &["outliner.delete_refs_clear", "outliner.delete_refs_keep"];
    assert_eq!(
        choose("editor.delete", &json!({ "clear_references": true }), DELETE),
        Some("outliner.delete_refs_clear")
    );
    assert_eq!(
        choose("editor.x", &json!({}), &["alpha", "beta"]),
        None,
        "nothing says which"
    );
    assert_eq!(
        choose("editor.x", &json!({ "op": "same" }), &["same one", "same two"]),
        None,
        "a tie"
    );
}

/// The values of a call can be paths, names and keys: none reaches the caption or the ids.
#[test]
fn no_parameter_value_reaches_the_screen() {
    let secret = format!("/home/{CANARY}/keys/{CANARY}.ron");
    let params = json!({
        "path": secret, "name": CANARY, "run": CANARY, "open": CANARY, "text": CANARY,
        "key": CANARY, "token": CANARY, "root": secret, "op": CANARY, "kind": CANARY,
        "values": { "user": CANARY },
    });
    for (method, _) in routes() {
        let shown = resolve(method, &params);
        let what = shown.what.unwrap_or_default();
        assert!(!what.contains(CANARY), "{method}: {what}");
        assert!(
            shown.route.iter().all(|id| !id.contains(CANARY)),
            "{method}: {:?}",
            shown.route
        );
    }
}

#[test]
fn every_tool_window_title_is_in_the_catalog() {
    for (opener, key, english) in WINDOWS {
        assert!(agent_parity::find(opener).is_some(), "{opener} is no action");
        assert_eq!(crate::l10n::table_text(key, english), *english, "{key}");
        // A missing entry shows the English text, so ask with a text no catalog holds.
        assert_ne!(
            crate::l10n::table_text(key, "\u{0}"),
            "\u{0}",
            "{key} is in no catalog"
        );
    }
}
