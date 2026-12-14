// SPDX-License-Identifier: MPL-2.0
//! Live editor-language switching through the agent methods (`docs/specs/126-editor-localization.md`
//! § 7.5, § 12): `editor.set_language` changes the drawn shell on the next pass with no restart,
//! `editor.l10n_missing_keys` reports nothing for English and the test locales, and every refusal
//! carries its documented code.

use std::path::PathBuf;

use regia_agent::extension::AgentExtension;
use regia_app::prelude::*;
use regia_editor::editor_prefs::{EditorConfigPaths, PrefsStore};
use regia_editor::l10n::runtime::{CATALOG_FILE, LANGUAGE_PREF, OVERRIDE_DIR};
use regia_editor::l10n::{EditorLanguageRequest, EditorLanguageState};
use regia_editor::level_io;
use regia_editor::shell::EditorShell;
use serde_json::{Value, json};

/// The French test catalog: every single-line English message prefixed with `Fr `, so each
/// translated label is recognisable, and the language's own name.
fn french_catalog() -> String {
    let english = regia_editor::l10n::SHIPPED_CATALOGS
        .iter()
        .find(|(tag, _)| *tag == "en")
        .map(|(_, text)| *text)
        .unwrap_or_default();
    let mut out = String::new();
    for line in english.lines() {
        match line.split_once(" = ") {
            Some(("locale-name", _)) => out.push_str("locale-name = Français"),
            Some((key, value)) if key.starts_with("ed-") && !key.contains(' ') => {
                out.push_str(&format!("{key} = Fr {value}"));
            }
            _ => out.push_str(line),
        }
        out.push('\n');
    }
    out
}

/// A headless editor: the shell drawn by one egui pass per [`Editor::frame`], the agent surface
/// installed, and a temporary config directory (optionally holding the `fr` override catalog).
struct Editor {
    app: App,
    shell: EditorShell,
    ctx: egui::Context,
    dirs: Vec<PathBuf>,
}

impl Editor {
    fn new(name: &str, french: bool) -> Self {
        regia_editor::l10n::with(|state| *state = regia_editor::l10n::EditorL10n::default());
        let project = regia_test_utils::unique_temp_dir(&format!("{name}_project"));
        std::fs::create_dir_all(project.join("assets")).expect("assets");
        std::fs::write(project.join("Regia.toml"), "[project]\nname = \"L\"\n").expect("manifest");
        let config = regia_test_utils::unique_temp_dir(&format!("{name}_config"));
        std::fs::create_dir_all(&config).expect("config dir");
        if french {
            let dir = config.join(OVERRIDE_DIR).join("fr");
            std::fs::create_dir_all(&dir).expect("override dir");
            std::fs::write(dir.join(CATALOG_FILE), french_catalog()).expect("fr catalog");
        }
        let mut app = App::new();
        app.add_plugins(regia_scene::ScenePlugin);
        let open = level_io::new_level(app.world_mut());
        app.world_mut().insert_resource(open);
        app.world_mut().insert_resource(EditorConfigPaths {
            dir: Some(config.clone()),
        });
        regia_editor::agent_ext::install(app.world_mut());
        let shell = EditorShell::new(None, Some(project.clone()));
        Self {
            app,
            shell,
            ctx: egui::Context::default(),
            dirs: vec![project, config],
        }
    }

    fn config(&self) -> PathBuf {
        self.dirs[1].clone()
    }

    fn world(&mut self) -> &mut World {
        self.app.world_mut()
    }

    /// One egui pass of the shell; the text of every menu item it drew.
    fn frame(&mut self) -> Vec<String> {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1600.0, 1000.0),
            )),
            ..Default::default()
        };
        let (shell, app) = (&mut self.shell, &mut self.app);
        let mut drawn = Vec::new();
        let mut output = self.ctx.run_ui(raw, |ui| {
            let ((), items) =
                regia_editor::agent_parity::record_menus(|| shell.ui(ui, app.world_mut(), None));
            drawn = items;
        });
        output.textures_delta.clear();
        drawn.into_iter().map(|item| item.text).collect()
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value, (String, Value)> {
        call(self.world(), method, params)
    }

    /// One plain egui pass of the shell (menus closed); every text run it drew with its bounds.
    fn text_runs(&mut self) -> Vec<(String, egui::Rect)> {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1600.0, 1000.0),
            )),
            ..Default::default()
        };
        let (shell, app) = (&mut self.shell, &mut self.app);
        let mut output = self.ctx.run_ui(raw, |ui| shell.ui(ui, app.world_mut(), None));
        output.textures_delta.clear();
        fn visit(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
            match shape {
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| visit(s, out)),
                egui::Shape::Text(text) if !text.galley.text().trim().is_empty() => {
                    out.push((text.galley.text().to_owned(), text.visual_bounding_rect()));
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for clipped in &output.shapes {
            visit(&clipped.shape, &mut out);
        }
        out
    }
}

/// The bounds of the first drawn run whose text is `text`, among runs in the top `strip` points.
fn run_at_top(runs: &[(String, egui::Rect)], text: &str, strip: f32) -> egui::Rect {
    runs.iter()
        .find(|(t, rect)| t == text && rect.top() < strip)
        .map(|(_, rect)| *rect)
        .unwrap_or_else(|| {
            let top: Vec<&String> = runs
                .iter()
                .filter(|(_, r)| r.top() < strip)
                .map(|(t, _)| t)
                .collect();
            panic!("`{text}` is not drawn in the top {strip} points: {top:?}")
        })
}

impl Drop for Editor {
    fn drop(&mut self) {
        for dir in &self.dirs {
            std::fs::remove_dir_all(dir).ok();
        }
    }
}

/// Calls an editor agent method; on failure the error's code and its whole `data`.
fn call(world: &mut World, method: &str, params: Value) -> Result<Value, (String, Value)> {
    if world.get_resource::<AgentExtension>().is_none() {
        regia_editor::agent_ext::install(world);
    }
    let extension = world.resource::<AgentExtension>().clone();
    let Some((_, handler)) = extension.method(method) else {
        return Err((format!("{method} is not registered"), Value::Null));
    };
    handler(world, &params).map_err(|e| {
        let data = e.data.clone().unwrap_or(Value::Null);
        let code = data
            .get("code")
            .and_then(Value::as_str)
            .map_or_else(|| e.message.clone(), str::to_owned);
        (code, data)
    })
}

/// The undo stack's position (language and preferences never reach it).
fn undo_position(world: &World) -> (u64, Option<u64>) {
    world
        .get_resource::<regia_editor::command::UndoStack>()
        .map_or((0, None), |stack| (stack.revision(), stack.top_entry_id()))
}

fn french(texts: &[String]) -> usize {
    texts.iter().filter(|t| t.starts_with("Fr ")).count()
}

/// § 7.5: the `fr` override loads, `editor.set_language fr` changes the drawn menu bar on the next
/// pass (same shell, same egui context, no restart), the generation moves by one, nothing reaches
/// the undo stack, switching back restores the English text, and `persist: true` writes the
/// preference.
#[test]
fn language_switch_is_live() {
    let mut ed = Editor::new("l10n_switch", true);
    let english = ed.frame();
    assert!(
        english.len() > 40,
        "the menu bar drew only {} items",
        english.len()
    );
    assert_eq!(french(&english), 0, "English draws no French text");
    let before = ed.call("editor.get_language", json!({})).expect("get_language");
    assert_eq!(before["language"], "en");
    assert_eq!(before["rtl_text_supported"], false);
    let fr = before["available"]
        .as_array()
        .and_then(|list| list.iter().find(|e| e["tag"] == "fr"))
        .cloned()
        .unwrap_or_else(|| panic!("fr is not selectable: {before}"));
    assert_eq!(fr["name"], "Français");
    assert_eq!(fr["origin"], "override");
    assert_eq!(fr["direction"], "ltr");
    let g0 = before["generation"].as_u64().expect("generation");
    let undo = undo_position(ed.world());

    let switched = ed
        .call("editor.set_language", json!({ "language": "fr" }))
        .expect("set_language fr");
    assert_eq!(switched["language"], "fr");
    assert_eq!(switched["previous"], "en");
    assert_eq!(switched["direction"], "ltr");
    assert_eq!(switched["generation"].as_u64(), Some(g0 + 1));
    assert_eq!(switched["persisted"], false);

    let translated = ed.frame();
    assert_eq!(translated.len(), english.len(), "the same menu items are drawn");
    assert!(
        french(&translated) * 10 >= translated.len() * 9,
        "only {} of {} menu items show French text: {translated:?}",
        french(&translated),
        translated.len()
    );
    let after = ed.call("editor.get_language", json!({})).expect("get_language");
    assert_eq!(after["language"], "fr");
    assert_eq!(after["source"], "agent");
    assert_eq!(after["generation"].as_u64(), Some(g0 + 1));
    let state = ed.world().resource::<EditorLanguageState>().clone();
    assert_eq!(state.language, "fr");
    assert_eq!(state.generation, g0 + 1);
    assert_eq!(
        undo_position(ed.world()),
        undo,
        "a language switch is not an edit"
    );

    ed.call("editor.set_language", json!({ "language": "en" }))
        .expect("set_language en");
    assert_eq!(ed.frame(), english, "switching back restores the English text");

    let persisted = ed
        .call(
            "editor.set_language",
            json!({ "language": "fr", "persist": true }),
        )
        .expect("set_language fr, persist");
    assert_eq!(persisted["persisted"], true);
    let prefs = std::fs::read_to_string(ed.config().join("editor_prefs.ron")).expect("prefs file");
    assert!(
        prefs.contains(LANGUAGE_PREF) && prefs.contains("\"fr\""),
        "the preference is saved: {prefs}"
    );
    assert!(french(&ed.frame()) > 40);
    let state = ed.world().resource::<EditorLanguageState>().clone();
    assert_eq!(state.language, "fr");
    assert_eq!(state.source, "agent");
    assert_eq!(undo_position(ed.world()), undo);
}

/// § 12.3: English and the generated test locales have no missing, stale, mismatched, duplicate,
/// unresolved or unknown keys after the shell has drawn.
#[test]
fn missing_keys_reports_nothing() {
    let mut ed = Editor::new("l10n_missing", false);
    ed.frame();
    // The mirror taken at the next pass's start holds what the first pass resolved.
    ed.frame();
    for language in ["en", "en-XA", "ar-XB"] {
        let report = ed
            .call("editor.l10n_missing_keys", json!({ "language": language }))
            .unwrap_or_else(|e| panic!("l10n_missing_keys {language}: {e:?}"));
        assert_eq!(report["language"], language);
        assert!(
            report["keys"].as_u64().unwrap_or(0) > 1000,
            "{language}: {}",
            report["keys"]
        );
        for list in [
            "missing",
            "stale",
            "placeholder_mismatch",
            "duplicates",
            "unresolved",
            "unknown",
        ] {
            assert_eq!(report[list], json!([]), "{language}: {list} is not empty");
        }
    }
    let selected = ed
        .call("editor.l10n_missing_keys", json!({}))
        .expect("default language");
    assert_eq!(selected["language"], "en");
}

/// § 12.1: each refusal carries its code; an unknown language lists the selectable ones; a failed
/// preference write names the language and still queues the switch; none touches the undo stack.
#[test]
fn set_language_errors_are_coded() {
    let mut ed = Editor::new("l10n_errors", false);
    ed.frame();
    let undo = undo_position(ed.world());

    let (code, _) = ed
        .call("editor.set_language", json!({ "language": "fr_FR!" }))
        .expect_err("not a tag");
    assert_eq!(code, "l10n_bad_language_tag");
    let (code, _) = ed
        .call("editor.set_language", json!({ "language": "" }))
        .expect_err("empty");
    assert_eq!(code, "l10n_bad_language_tag");

    let (code, data) = ed
        .call("editor.set_language", json!({ "language": "zz" }))
        .expect_err("no zz catalog");
    assert_eq!(code, "l10n_unknown_language");
    let available = data["available"].as_array().cloned().unwrap_or_default();
    for tag in ["en", "en-XA", "en-XD", "ar-XB"] {
        assert!(available.contains(&json!(tag)), "{tag} missing from {data}");
    }

    for params in [
        json!({}),
        json!({ "language": 7 }),
        json!({ "language": "en", "persist": "yes" }),
    ] {
        let (code, _) = ed
            .call("editor.set_language", params)
            .expect_err("invalid parameter type or missing language");
        assert_eq!(code, "invalid_params");
    }
    assert!(
        ed.world().get_resource::<EditorLanguageRequest>().is_none(),
        "a refused call queues nothing"
    );

    let (code, _) = ed
        .call("editor.l10n_missing_keys", json!({ "language": "zz" }))
        .expect_err("no zz catalog");
    assert_eq!(code, "l10n_unknown_language");
    let (code, _) = ed
        .call("editor.l10n_missing_keys", json!({ "language": "a b" }))
        .expect_err("not a tag");
    assert_eq!(code, "l10n_bad_language_tag");

    // A preferences file a newer editor wrote is read-only: the switch is queued, the write refused.
    ed.world().insert_resource(PrefsStore {
        loaded: true,
        read_only: Some("written by a newer editor".to_owned()),
        ..Default::default()
    });
    let (code, data) = ed
        .call(
            "editor.set_language",
            json!({ "language": "en-XA", "persist": true }),
        )
        .expect_err("read-only preferences");
    assert_eq!(code, "l10n_pref_write_failed");
    assert_eq!(data["language"], "en-XA");
    let queued = ed.world().get_resource::<EditorLanguageRequest>().cloned();
    assert_eq!(queued.map(|r| r.language).as_deref(), Some("en-XA"));
    ed.frame();
    let state = ed.world().resource::<EditorLanguageState>().clone();
    assert_eq!(state.language, "en-XA");
    assert!(state.pseudo);
    assert_eq!(
        undo_position(ed.world()),
        undo,
        "refusals and switches are not edits"
    );
}

/// Start-up skips unavailable hints in priority order and keeps the chosen source.
#[test]
fn startup_language_priority_skips_unavailable_catalogs() {
    use regia_editor::l10n::{EditorL10n, EditorLanguageHints};
    let cases = [
        (
            Some("en-XD"),
            Some("en-XA"),
            Some("fr"),
            Some("fr-CA"),
            "en-XD",
            "flag",
        ),
        (
            Some("zz"),
            Some("en-XA"),
            Some("fr"),
            Some("fr-CA"),
            "en-XA",
            "environment",
        ),
        (None, Some("zz"), Some("fr"), Some("en"), "fr", "settings"),
        (None, None, Some("system"), Some("fr-CA"), "fr", "os"),
        (None, None, Some("zz"), Some("zz"), "en", "project"),
    ];
    for (flag, env, pref, os, expected, source) in cases {
        let mut state = EditorL10n::new(&[
            ("en", "locale-name = English\ned-test-label = Hello"),
            ("fr", "locale-name = Français\ned-test-label = Bonjour"),
        ]);
        state.start(
            &EditorLanguageHints {
                flag: flag.map(str::to_owned),
                env: env.map(str::to_owned),
                os: os.map(str::to_owned),
            },
            pref,
        );
        assert_eq!(state.language(), expected);
        assert_eq!(state.source().name(), source);
    }
}

/// The preferences agent method uses the same live queue, preserves undo and supports reset.
#[test]
fn language_preference_switches_on_the_next_pass() {
    let mut ed = Editor::new("l10n_preference", true);
    let english = ed.frame();
    let undo = undo_position(ed.world());
    let generation = ed.world().resource::<EditorLanguageState>().generation;
    ed.call(
        "editor.prefs_set",
        json!({"values": {"appearance.language": "fr"}}),
    )
    .expect("set language preference");
    let translated = ed.frame();
    assert!(french(&translated) * 10 >= translated.len() * 9);
    let after = ed.call("editor.get_language", json!({})).expect("get language");
    assert_eq!(after["language"], "fr");
    assert_eq!(after["source"], "settings");
    assert_eq!(after["generation"], generation + 1);
    assert_eq!(undo_position(ed.world()), undo);
    ed.call("editor.prefs_reset", json!({"keys": ["appearance.language"]}))
        .expect("reset language preference");
    assert_eq!(ed.frame(), english);
    assert_eq!(ed.world().resource::<EditorLanguageState>().language, "en");
    assert_eq!(undo_position(ed.world()), undo);
}

/// Generating the RTL catalog is part of the switch, so its reported generation is reached once.
#[test]
fn first_bidi_switch_reports_the_generation_it_reaches() {
    let mut ed = Editor::new("l10n_bidi_generation", false);
    ed.frame();
    let before = ed.world().resource::<EditorLanguageState>().generation;
    let response = ed
        .call("editor.set_language", json!({"language": "ar-XB"}))
        .expect("select bidi test locale");
    assert_eq!(response["generation"], before + 1);
    ed.frame();
    let state = ed.world().resource::<EditorLanguageState>();
    assert_eq!(state.language, "ar-XB");
    assert_eq!(state.direction, "rtl");
    assert_eq!(response["generation"], state.generation);
    ed.call("editor.set_language", json!({"language": "ar-XB"}))
        .expect("select current locale");
    ed.frame();
    assert_eq!(
        ed.world().resource::<EditorLanguageState>().generation,
        before + 1
    );
}

fn write_override(ed: &Editor, tag: &str, text: &str) {
    let dir = ed.config().join(OVERRIDE_DIR).join(tag);
    std::fs::create_dir_all(&dir).expect("override directory");
    let temporary = dir.join("editor.ftl.pending");
    std::fs::write(&temporary, text).expect("temporary catalog");
    std::fs::rename(temporary, dir.join(CATALOG_FILE)).expect("publish catalog");
}

/// A catalog discovered after startup joins the same switch revision as its selection.
#[test]
fn late_catalog_switch_reports_the_generation_it_reaches() {
    let mut ed = Editor::new("l10n_late_catalog", false);
    ed.frame();
    let before = ed.world().resource::<EditorLanguageState>().generation;
    write_override(&ed, "fr", &french_catalog());
    let response = ed
        .call("editor.set_language", json!({"language": "fr"}))
        .expect("select new override");
    ed.frame();
    let state = ed.world().resource::<EditorLanguageState>();
    assert_eq!(state.language, "fr");
    assert_eq!(state.generation, before + 1);
    assert_eq!(response["generation"], state.generation);
}

/// Refreshing the selected catalog advances once; repeating it without edits does not advance.
#[test]
fn changed_catalog_refresh_reports_the_generation_it_reaches() {
    let mut ed = Editor::new("l10n_refresh_catalog", true);
    ed.frame();
    ed.call("editor.set_language", json!({"language": "fr"}))
        .expect("select fr");
    ed.frame();
    let before = ed.world().resource::<EditorLanguageState>().generation;
    write_override(&ed, "fr", &french_catalog().replace("Fr ", "Nouveau "));
    let response = ed
        .call("editor.set_language", json!({"language": "fr"}))
        .expect("refresh fr");
    assert!(ed.frame().iter().any(|text| text.starts_with("Nouveau ")));
    let state = ed.world().resource::<EditorLanguageState>();
    assert_eq!(state.generation, before + 1);
    assert_eq!(response["generation"], state.generation);
    let response = ed
        .call("editor.set_language", json!({"language": "fr"}))
        .expect("unchanged fr");
    ed.frame();
    assert_eq!(response["generation"], before + 1);
    assert_eq!(
        ed.world().resource::<EditorLanguageState>().generation,
        before + 1
    );
}

/// An invalid catalog discovered after startup is refused before a switch is queued.
#[test]
fn malformed_late_catalog_is_refused() {
    for (directory, text, selected) in [
        ("fr", "ed-broken = {\n".to_owned(), "fr"),
        ("fr_FR", french_catalog(), "fr-FR"),
        ("FR_", french_catalog(), "fr"),
    ] {
        let mut ed = Editor::new("l10n_bad_late_catalog", false);
        ed.frame();
        let before = ed.world().resource::<EditorLanguageState>().generation;
        write_override(&ed, directory, &text);
        let (code, _) = ed
            .call("editor.set_language", json!({"language": selected}))
            .expect_err("malformed new catalog or noncanonical directory");
        assert_eq!(code, "l10n_unknown_language");
        assert!(ed.world().get_resource::<EditorLanguageRequest>().is_none());
        ed.frame();
        assert_eq!(ed.world().resource::<EditorLanguageState>().generation, before);
    }
}

/// Tag matching ignores case without losing translation, generation or undo guarantees.
#[test]
fn case_insensitive_override_is_selectable() {
    let mut ed = Editor::new("l10n_case_catalog", false);
    ed.frame();
    let before = ed.world().resource::<EditorLanguageState>().generation;
    let undo = undo_position(ed.world());
    write_override(&ed, "FR", &french_catalog());
    let response = ed
        .call("editor.set_language", json!({"language": "fr"}))
        .expect("select uppercase catalog with lowercase tag");
    let translated = ed.frame();
    assert!(french(&translated) * 10 >= translated.len() * 9);
    let state = ed.world().resource::<EditorLanguageState>();
    assert!(state.language.eq_ignore_ascii_case("fr"));
    assert_eq!(state.generation, before + 1);
    assert_eq!(response["generation"], state.generation);
    assert_eq!(undo_position(ed.world()), undo);
}

/// The shipped German catalog covers the shell (spec 126 § 4.1): after `editor.set_language de`
/// the menu bar, its menus and the default dock's panels draw with no key falling back to English
/// and none unresolved, the language reports its own name, and the switch stays off the undo
/// stack.
#[test]
fn german_shell_shows_no_english() {
    let mut ed = Editor::new("l10n_german", false);
    let english = ed.frame();
    let before = ed.call("editor.get_language", json!({})).expect("get_language");
    let de = before["available"]
        .as_array()
        .and_then(|list| list.iter().find(|e| e["tag"] == "de"))
        .cloned()
        .unwrap_or_else(|| panic!("de is not selectable: {before}"));
    assert_eq!(de["name"], "Deutsch");
    assert_eq!(de["origin"], "embedded");
    let undo = undo_position(ed.world());
    ed.call("editor.set_language", json!({ "language": "de" }))
        .expect("set_language de");
    let german = ed.frame();
    assert_eq!(german.len(), english.len(), "the same menu items are drawn");
    let fell_back = regia_editor::l10n::fell_back();
    assert!(
        fell_back.is_empty(),
        "{} drawn key(s) fell back to English: {:?}",
        fell_back.len(),
        fell_back.iter().take(20).collect::<Vec<_>>()
    );
    // Names that read the same in both languages (Prefab, Decal, Spline) stay; the fallback list
    // above is the coverage check, this one shows the switch reached the menus.
    let translated = german.iter().zip(&english).filter(|(de, en)| de != en).count();
    assert!(
        translated * 4 >= german.len() * 3,
        "only {translated} of {} menu items changed: {german:?}",
        german.len()
    );
    // The mirror taken at the next pass's start holds what the German pass resolved.
    ed.frame();
    let state = ed.world().resource::<EditorLanguageState>().clone();
    assert_eq!(state.language, "de");
    assert!(state.unresolved.is_empty(), "unresolved: {:?}", state.unresolved);
    assert_eq!(
        undo_position(ed.world()),
        undo,
        "a language switch is not an edit"
    );
}

/// Spec 126 § 9.2: under the right-to-left test locale the menu bar starts at the right edge (its
/// first menu right of its last), the status bar and toolbars follow, and switching back restores
/// the left-to-right positions; the mirroring is layout only, never an edit.
#[test]
fn rtl_test_locale_mirrors_the_shell() {
    let mut ed = Editor::new("l10n_rtl", false);
    ed.text_runs();
    let ltr = ed.text_runs();
    let (file, help) = (
        regia_editor::menus::menu_title_text("File"),
        regia_editor::menus::menu_title_text("Help"),
    );
    let (ltr_file, ltr_help) = (run_at_top(&ltr, &file, 40.0), run_at_top(&ltr, &help, 40.0));
    assert!(
        ltr_file.center().x < ltr_help.center().x,
        "left to right: File left of Help"
    );
    assert!(!regia_editor::l10n::mirrored());
    let undo = undo_position(ed.world());

    ed.call("editor.set_language", json!({ "language": "ar-XB" }))
        .expect("set_language ar-XB");
    ed.text_runs();
    let rtl = ed.text_runs();
    assert!(regia_editor::l10n::mirrored(), "ar-XB is right to left");
    let (file, help) = (
        regia_editor::menus::menu_title_text("File"),
        regia_editor::menus::menu_title_text("Help"),
    );
    let (rtl_file, rtl_help) = (run_at_top(&rtl, &file, 40.0), run_at_top(&rtl, &help, 40.0));
    assert!(
        rtl_file.center().x > rtl_help.center().x,
        "right to left: File ({rtl_file:?}) right of Help ({rtl_help:?})"
    );
    assert!(
        rtl_file.center().x > 800.0,
        "the menu bar starts at the right half: {rtl_file:?}"
    );
    assert_eq!(undo_position(ed.world()), undo, "mirroring is not an edit");

    ed.call("editor.set_language", json!({ "language": "en" }))
        .expect("set_language en");
    ed.text_runs();
    let back = ed.text_runs();
    let file = regia_editor::menus::menu_title_text("File");
    assert_eq!(
        run_at_top(&back, &file, 40.0),
        ltr_file,
        "switching back restores the layout"
    );
}

/// The editor's font table with the theme's default fonts (`theme::font_definitions`, the table
/// `theme::apply` installs), optionally without the script subsets whose key contains one of `drop`.
fn editor_fonts(drop: &[&str]) -> egui::FontDefinitions {
    let mut defs = regia_editor::theme::font_definitions(&regia_editor::theme::FontSet::default());
    if !drop.is_empty() {
        let gone = |key: &str| key.starts_with("regia_ui:") && drop.iter().any(|d| key.contains(d));
        defs.font_data.retain(|key, _| !gone(key));
        for list in defs.families.values_mut() {
            list.retain(|key| !gone(key));
        }
    }
    defs
}

/// Whether every visible character of `text` draws with a glyph of its own in the proportional
/// family: `has_glyph`, or (for a character the family's replacement face owns, where epaint 0.36's
/// `has_glyph` answers `false`) an atlas cell other than the replacement box's.
fn draws_all(fonts: &mut egui::epaint::text::Fonts, text: &str) -> bool {
    let font = egui::FontId::proportional(14.0);
    let cell = |fonts: &mut egui::epaint::text::Fonts, ch: char| {
        let galley = fonts.with_pixels_per_point(1.0).layout_no_wrap(
            ch.to_string(),
            font.clone(),
            egui::Color32::WHITE,
        );
        galley
            .rows
            .first()
            .and_then(|row| row.row.glyphs.first())
            .map(|g| {
                [
                    g.uv_rect.min[0],
                    g.uv_rect.min[1],
                    g.uv_rect.max[0],
                    g.uv_rect.max[1],
                ]
            })
    };
    let replacement = cell(fonts, '◻');
    text.chars()
        .filter(|c| !c.is_whitespace())
        .all(|ch| fonts.has_glyph(&font, ch) || cell(fonts, ch).is_some_and(|own| Some(own) != replacement))
}

/// Spec 126 § 10: kana and kanji draw from the `regia_ui:` CJK subset at the end of the editor's
/// proportional chain, and draw as replacement boxes without it.
#[test]
fn cjk_label_renders_with_the_fallback_font() {
    use egui::epaint::text::{Fonts, TextOptions};
    let label = "ファイルを開く 保存";
    let mut with = Fonts::new(TextOptions::default(), editor_fonts(&[]));
    assert!(
        draws_all(&mut with, label),
        "the editor's font table draws {label:?}"
    );
    let mut without = Fonts::new(
        TextOptions::default(),
        editor_fonts(&["NotoSansSC", "NotoSansKR"]),
    );
    assert!(
        !draws_all(&mut without, label),
        "without the CJK subsets {label:?} must fall to the replacement box, so the subset is the face drawing it"
    );
    assert!(draws_all(&mut without, "File"), "control: Latin still draws");
}

/// Spec 126 § 10: every character of every shipped editor catalog, and of the `en-XA`
/// pseudo-localization of English, has a glyph in the font chain the editor installs.
#[test]
fn editor_catalogs_have_glyphs() {
    use regia_ui::loc_glyphs::{FontChain, FontCoverage, check_glyphs};
    let defs = editor_fonts(&[]);
    let mut chain = FontChain::default();
    for key in defs
        .families
        .get(&egui::FontFamily::Proportional)
        .into_iter()
        .flatten()
    {
        if let Some(data) = defs.font_data.get(key)
            && let Some(coverage) = FontCoverage::from_font_data(key.clone(), &data.font)
        {
            chain.push(coverage);
        }
    }
    assert!(
        chain.fonts.len() > 3,
        "the chain holds the theme, egui and script faces"
    );
    let locales: Vec<(String, Vec<(String, String)>)> = regia_editor::l10n::SHIPPED_CATALOGS
        .iter()
        .map(|(tag, text)| {
            (
                (*tag).to_owned(),
                vec![(format!("{tag}/editor.ftl"), (*text).to_owned())],
            )
        })
        .collect();
    assert!(locales.len() >= 2, "English and at least one translation ship");
    let report = check_glyphs(&locales, "en", &chain, true);
    let found: Vec<&str> = report.findings.iter().map(|f| f.message.as_str()).collect();
    assert!(
        found.is_empty(),
        "characters with no glyph:\n{}",
        found.join("\n")
    );
    assert!(report.charsets.get("de").is_some_and(|set| set.contains(&'ü')));
}

/// Spec 126 § 9.3 items 1-2, recorded: one Arabic word lays out as one run of glyphs, and a
/// two-word Arabic label places its words left to right in logical order (epaint 0.36 places runs
/// left to right and does not reorder them by UAX #9). A later egui that reorders runs fails the
/// second assertion, which is the signal to revisit § 9.3.
#[test]
fn rtl_run_layout_is_recorded() {
    use egui::epaint::text::{Fonts, TextOptions};
    let mut fonts = Fonts::new(TextOptions::default(), editor_fonts(&[]));
    let font = egui::FontId::proportional(14.0);
    let mut layout = |text: &str| {
        fonts
            .with_pixels_per_point(1.0)
            .layout_no_wrap(text.to_owned(), font.clone(), egui::Color32::WHITE)
    };
    let word = "مرحبا";
    let galley = layout(word);
    assert_eq!(galley.rows.len(), 1, "one row");
    let glyphs = &galley.rows[0].row.glyphs;
    assert!(!glyphs.is_empty(), "the word lays out");
    assert!(
        glyphs.iter().all(|g| word.contains(g.chr)),
        "every glyph maps back to a character of the word: {:?}",
        glyphs.iter().map(|g| g.chr).collect::<String>()
    );

    let (first, second) = ("سجل", "مرحبا");
    let label = format!("{first} {second}");
    let galley = layout(&label);
    assert_eq!(galley.rows.len(), 1, "one row");
    let xs = |set: &str| -> Vec<f32> {
        galley.rows[0]
            .row
            .glyphs
            .iter()
            .filter(|g| set.contains(g.chr))
            .map(|g| g.pos.x)
            .collect()
    };
    let (a, b) = (xs(first), xs(second));
    assert!(!a.is_empty() && !b.is_empty(), "both words lay out");
    let a_max = a.iter().copied().fold(f32::MIN, f32::max);
    let b_min = b.iter().copied().fold(f32::MAX, f32::min);
    assert!(
        a_max < b_min,
        "egui 0.36 places the logical first word left of the second (a {a:?}, b {b:?})"
    );
}
