// SPDX-License-Identifier: MPL-2.0
//! Draft translations in the Localization panel (ADR-16755): stored under `localization-drafts/`, flagged in
//! the table until a reviewer promotes them, never counted or exported as translated.

use super::*;

const DRAFT_FILE: &str = "localization-drafts/fr/main.ftl";
const FR_FILE: &str = "assets/localization/fr/main.ftl";

/// The fixture with a machine draft of `menu-quit`, made against the current source text.
fn drafted(name: &str) -> PathBuf {
    let dir = fixture(name);
    write(
        &dir,
        DRAFT_FILE,
        &format!(
            "# regia-source: {}\n# regia-draft: machine\nmenu-quit = Quitter le jeu\n",
            source_hash("Quit")
        ),
    );
    dir
}

fn fr_cell(world: &mut World, key: &str) -> Value {
    table_row(world, key)["cells"]["fr"].clone()
}

fn fr_coverage(world: &mut World) -> Value {
    let table = call(world, "editor.loc_table", json!({ "locale": "fr" })).expect("table");
    table["coverage"][0].clone()
}

fn filtered(world: &mut World, filter: &str) -> Vec<String> {
    let table = call(
        world,
        "editor.loc_table",
        json!({ "locale": "fr", "filter": filter }),
    )
    .expect("table");
    table["rows"]
        .as_array()
        .expect("rows")
        .iter()
        .map(|r| r["key"].as_str().expect("key").to_owned())
        .collect()
}

#[test]
fn a_draft_is_flagged_until_a_reviewer_promotes_it() {
    let dir = drafted("loc-draft-promote");
    let mut world = world_with(&dir);
    let before = read(&dir, FR_FILE).expect("fr");
    let draft_before = read(&dir, DRAFT_FILE);

    let cell = fr_cell(&mut world, "menu-quit");
    assert_eq!(cell["state"], "draft", "{cell}");
    assert_eq!(cell["text"], Value::Null, "the reviewed catalog has no text");
    assert_eq!(cell["draft"]["text"], "Quitter le jeu");
    assert_eq!(cell["draft"]["origin"], "machine");
    assert_eq!(cell["draft"]["stale"], false);
    assert_eq!(cell["draft"]["file"], DRAFT_FILE);
    assert_eq!(cell["draft"]["line"], 3);
    assert_eq!(filtered(&mut world, "draft"), ["menu-quit"]);
    assert!(filtered(&mut world, "untranslated").contains(&"menu-quit".to_owned()));
    let coverage = fr_coverage(&mut world);
    assert_eq!(coverage["translated"], 3, "a draft is not a translation");

    let out = call(
        &mut world,
        "editor.loc_draft_promote",
        json!({ "locale": "fr", "keys": ["menu-quit"] }),
    )
    .expect("promotes");
    assert_eq!(out["promoted"], json!(["menu-quit"]));
    assert_eq!(out["files"], json!([FR_FILE, DRAFT_FILE]));
    let text = read(&dir, FR_FILE).expect("fr");
    assert!(
        text.ends_with(&format!(
            "# regia-source: {}\nmenu-quit = Quitter le jeu\n",
            source_hash("Quit")
        )),
        "{text}"
    );
    assert!(!text.contains("regia-draft"), "{text}");
    assert_eq!(read(&dir, DRAFT_FILE).as_deref(), Some(""));
    let cell = fr_cell(&mut world, "menu-quit");
    assert_eq!(cell["state"], "translated");
    assert_eq!(cell["draft"], Value::Null);
    assert!(filtered(&mut world, "draft").is_empty());
    assert_eq!(fr_coverage(&mut world)["translated"], 4);

    // One undo step takes the promotion back, in both files.
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(read(&dir, FR_FILE), Some(before));
    assert_eq!(read(&dir, DRAFT_FILE), draft_before);
    assert_eq!(fr_cell(&mut world, "menu-quit")["state"], "draft");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_draft_marked_inside_a_catalog_is_flagged_and_promoted_in_place() {
    let dir = fixture("loc-draft-in-catalog");
    write(
        &dir,
        FR_FILE,
        "# regia-draft: human\nmenu-quit = Quitter ?\nmenu-start = Lancer\n",
    );
    let mut world = world_with(&dir);
    let cell = fr_cell(&mut world, "menu-quit");
    assert_eq!(cell["state"], "draft", "{cell}");
    assert_eq!(cell["draft"]["origin"], "human");
    call(
        &mut world,
        "editor.loc_draft_promote",
        json!({ "locale": "fr", "keys": ["menu-quit"] }),
    )
    .expect("promotes");
    assert_eq!(
        read(&dir, FR_FILE).expect("fr"),
        format!(
            "# regia-source: {}\nmenu-quit = Quitter ?\nmenu-start = Lancer\n",
            source_hash("Quit")
        )
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_draft_beside_a_reviewed_text_leaves_the_reviewed_text_in_place() {
    let dir = drafted("loc-draft-beside");
    write(
        &dir,
        DRAFT_FILE,
        "# regia-draft: machine\nmenu-start = Commencer la partie\n",
    );
    let mut world = world_with(&dir);
    let cell = fr_cell(&mut world, "menu-start");
    assert_eq!(cell["state"], "translated");
    assert_eq!(cell["text"], "Démarrer");
    assert_eq!(cell["draft"]["text"], "Commencer la partie");
    assert_eq!(filtered(&mut world, "draft"), ["menu-start"]);
    call(
        &mut world,
        "editor.loc_draft_promote",
        json!({ "locale": "fr", "keys": ["menu-start"] }),
    )
    .expect("promotes");
    assert_eq!(fr_cell(&mut world, "menu-start")["text"], "Commencer la partie");
    assert!(
        read(&dir, FR_FILE)
            .expect("fr")
            .contains("menu-start = Commencer la partie\n    .title = Démarrer le jeu\n"),
        "the message's attribute stays"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_stale_draft_needs_an_explicit_yes() {
    let dir = drafted("loc-draft-stale");
    write(
        &dir,
        DRAFT_FILE,
        &format!(
            "# regia-source: {}\n# regia-draft: machine\nmenu-quit = Partir\n",
            source_hash("Leave")
        ),
    );
    let mut world = world_with(&dir);
    assert_eq!(fr_cell(&mut world, "menu-quit")["draft"]["stale"], true);
    let promote = |allow: bool| json!({ "locale": "fr", "keys": ["menu-quit"], "allow_stale": allow });
    let e = call(&mut world, "editor.loc_draft_promote", promote(false)).expect_err("stale");
    assert_eq!(reason(&e), "loc_panel_draft_stale");
    assert_eq!(fr_cell(&mut world, "menu-quit")["state"], "draft");
    call(&mut world, "editor.loc_draft_promote", promote(true)).expect("promotes");
    assert_eq!(fr_cell(&mut world, "menu-quit")["state"], "translated");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn drafts_are_written_apart_from_the_catalogs_and_discarded() {
    let dir = fixture("loc-draft-set");
    let mut world = world_with(&dir);
    let catalog = read(&dir, FR_FILE);
    let out = call(
        &mut world,
        "editor.loc_draft_set",
        json!({ "key": "menu-quit", "locale": "fr", "text": "Quitter" }),
    )
    .expect("sets");
    assert_eq!(out["file"], DRAFT_FILE);
    assert_eq!(out["created"], true);
    assert_eq!(
        out["origin"], "machine",
        "an agent's draft is a machine draft by default"
    );
    let line = |text: &str, origin: &str| {
        format!(
            "# regia-source: {}\n# regia-draft: {origin}\nmenu-quit = {text}\n",
            source_hash("Quit")
        )
    };
    assert_eq!(read(&dir, DRAFT_FILE), Some(line("Quitter", "machine")));
    assert_eq!(read(&dir, FR_FILE), catalog, "the reviewed catalog is untouched");

    // Setting it again rewrites the entry in place.
    call(
        &mut world,
        "editor.loc_draft_set",
        json!({ "key": "menu-quit", "locale": "fr", "text": "Sortir", "origin": "human" }),
    )
    .expect("sets");
    assert_eq!(read(&dir, DRAFT_FILE), Some(line("Sortir", "human")));

    // A second key joins the file, and discarding the first leaves it alone.
    call(
        &mut world,
        "editor.loc_draft_set",
        json!({ "key": "menu-start", "locale": "fr", "text": "Jouer" }),
    )
    .expect("sets");
    let out = call(
        &mut world,
        "editor.loc_draft_discard",
        json!({ "locale": "fr", "keys": ["menu-quit"] }),
    )
    .expect("discards");
    assert_eq!(out["discarded"], json!(["menu-quit"]));
    assert_eq!(fr_cell(&mut world, "menu-quit")["state"], "missing");
    assert_eq!(filtered(&mut world, "draft"), ["menu-start"]);
    assert_eq!(read(&dir, FR_FILE), catalog);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_reviewed_edit_of_a_drafted_key_retires_the_draft_in_the_same_step() {
    let dir = drafted("loc-draft-edit");
    let mut world = world_with(&dir);
    let draft_before = read(&dir, DRAFT_FILE);
    set_translation(&mut world, "menu-quit", "fr", "Quitter").expect("sets");
    let cell = fr_cell(&mut world, "menu-quit");
    assert_eq!(cell["state"], "translated");
    assert_eq!(cell["draft"], Value::Null);
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(read(&dir, DRAFT_FILE), draft_before);
    assert_eq!(fr_cell(&mut world, "menu-quit")["state"], "draft");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn draft_requests_that_cannot_be_met_are_refused() {
    let dir = drafted("loc-draft-errors");
    let mut world = world_with(&dir);
    for (name, params, code) in [
        (
            "editor.loc_draft_promote",
            json!({ "locale": "fr", "keys": ["credits"] }),
            "loc_panel_draft_not_found",
        ),
        (
            "editor.loc_draft_discard",
            json!({ "locale": "fr", "keys": ["credits"] }),
            "loc_panel_draft_not_found",
        ),
        (
            "editor.loc_draft_promote",
            json!({ "locale": "xx", "keys": ["menu-quit"] }),
            "loc_panel_locale_not_found",
        ),
        (
            "editor.loc_draft_set",
            json!({ "key": "menu-quit", "locale": "en", "text": "Quit" }),
            "loc_panel_draft_source_locale",
        ),
        (
            "editor.loc_draft_set",
            json!({ "key": "no-such", "locale": "fr", "text": "Rien" }),
            "loc_panel_key_not_found",
        ),
        (
            "editor.loc_draft_set",
            json!({ "key": "menu-quit", "locale": "fr", "text": "{ $" }),
            "loc_panel_bad_text",
        ),
        (
            "editor.loc_draft_set",
            json!({ "key": "menu-quit", "locale": "fr", "text": "Q", "origin": "robot" }),
            "loc_panel_draft_bad_origin",
        ),
    ] {
        let e = call(&mut world, name, params.clone()).expect_err("refused");
        assert_eq!(reason(&e), code, "{name} {params}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn drafts_of_a_language_the_project_does_not_have_are_reported() {
    let dir = fixture("loc-draft-unknown");
    write(&dir, "localization-drafts/pl/main.ftl", "menu-quit = Wyjdź\n");
    let mut world = world_with(&dir);
    let table = call(&mut world, "editor.loc_table", json!({})).expect("table");
    let issues = table["issues"].as_array().expect("issues");
    assert!(
        issues
            .iter()
            .any(|i| i["code"] == "loc_draft_unknown_locale" && i["locale"] == "pl"),
        "{issues:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_panel_promotes_the_selected_draft_from_its_button() {
    let dir = drafted("loc-draft-ui");
    let mut h = Headless::new(&dir);
    h.click("cell:menu-quit:fr");
    assert_eq!(
        h.panel().edit_text,
        "Quitter le jeu",
        "the box holds the draft's text"
    );
    h.click("draft-promote");
    assert!(h.panel().error.is_none(), "{:?}", h.panel().error);
    assert!(
        read(&dir, FR_FILE)
            .expect("fr")
            .contains("menu-quit = Quitter le jeu")
    );
    assert_eq!(read(&dir, DRAFT_FILE).as_deref(), Some(""));
    let _ = std::fs::remove_dir_all(&dir);
}
