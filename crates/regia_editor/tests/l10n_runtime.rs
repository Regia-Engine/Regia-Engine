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
        app.world_mut()
            .insert_resource(EditorConfigPaths::at(config.clone()));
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
        self.text_runs_at(egui::vec2(1600.0, 1000.0), Vec::new())
    }

    /// One plain egui pass of the shell at `size` with `events`; returns all clipped shapes.
    fn pass_shapes(&mut self, size: egui::Vec2, events: Vec<egui::Event>) -> Vec<egui::epaint::ClippedShape> {
        self.pass_shapes_at(size, events, None)
    }

    /// One plain egui pass of the shell at `size` with `events` and an explicit `time` (seconds).
    fn pass_shapes_at(
        &mut self,
        size: egui::Vec2,
        events: Vec<egui::Event>,
        time: Option<f64>,
    ) -> Vec<egui::epaint::ClippedShape> {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            events,
            time,
            ..Default::default()
        };
        let (shell, app) = (&mut self.shell, &mut self.app);
        let mut output = self.ctx.run_ui(raw, |ui| shell.ui(ui, app.world_mut(), None));
        output.textures_delta.clear();
        output.shapes
    }

    /// One plain egui pass of the shell at `size` with `events`; every non-empty text run with its bounds.
    fn text_runs_at(&mut self, size: egui::Vec2, events: Vec<egui::Event>) -> Vec<(String, egui::Rect)> {
        let shapes = self.pass_shapes(size, events);
        collect_texts(&shapes)
    }
}

fn collect_texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<(String, egui::Rect)> {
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
    for clipped in shapes {
        visit(&clipped.shape, &mut out);
    }
    out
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

/// Whether a run cut only at its clip's bottom edge comes fully into view once the region under it
/// is scrolled down with the mouse wheel: a row below the fold of a scrolling list or tab body.
fn scrolls_into_view(ed: &mut Editor, size: egui::Vec2, c: &regia_editor::a11y_audit::ClippedText) -> bool {
    let bottom_only = c.bounds.top() >= c.clip.top() - 0.5
        && c.bounds.left() >= c.clip.left() - 0.5
        && c.bounds.right() <= c.clip.right() + 0.5
        && c.bounds.bottom() > c.clip.bottom();
    if !bottom_only {
        return false;
    }
    let at = egui::pos2(
        c.bounds
            .center()
            .x
            .clamp(c.clip.left() + 2.0, c.clip.right() - 2.0),
        c.clip.bottom() - 3.0,
    );
    let need = c.bounds.bottom() - c.clip.bottom() + 8.0;
    let wheel = |dy: f32| egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(0.0, dy),
        phase: egui::TouchPhase::Move,
        modifiers: egui::Modifiers::NONE,
    };
    ed.pass_shapes(size, vec![egui::Event::PointerMoved(at)]);
    let mut shown = false;
    for i in 0..30 {
        let events = if i == 0 {
            vec![egui::Event::PointerMoved(at), wheel(-need)]
        } else {
            Vec::new()
        };
        let shapes = ed.pass_shapes(size, events);
        if shown_whole_above(&shapes, &c.text, c.bounds.top()) {
            shown = true;
            break;
        }
    }
    ed.pass_shapes(size, vec![egui::Event::PointerMoved(at), wheel(need)]);
    for _ in 0..30 {
        ed.pass_shapes(size, Vec::new());
    }
    ed.pass_shapes(size, vec![egui::Event::PointerGone]);
    ed.pass_shapes(size, Vec::new());
    shown
}

/// Whether a pass draws a run of `text` whole inside its clip, above `top`.
fn shown_whole_above(shapes: &[egui::epaint::ClippedShape], text: &str, top: f32) -> bool {
    fn visit(shape: &egui::Shape, clip: egui::Rect, text: &str, top: f32) -> bool {
        match shape {
            egui::Shape::Vec(shapes) => shapes.iter().any(|s| visit(s, clip, text, top)),
            egui::Shape::Text(t) => {
                let bounds = t.visual_bounding_rect();
                t.galley.text() == text && bounds.top() < top - 0.5 && clip.expand(0.5).contains_rect(bounds)
            }
            _ => false,
        }
    }
    shapes.iter().any(|c| visit(&c.shape, c.clip_rect, text, top))
}

/// Spec 126 § 8.1, § 14: every built-in panel drawn under `en-XA` at 1920×1080 has no clipped text
/// runs (scroll-area rows cut only at the bottom fold that scroll whole into view are excluded).
#[test]
fn pseudo_locale_has_no_clipped_labels() {
    let size = egui::vec2(1920.0, 1080.0);
    let mut ed = Editor::new("l10n_pseudo_clip", false);
    ed.pass_shapes(size, Vec::new());
    ed.call("editor.set_language", json!({ "language": "en-XA" }))
        .expect("set_language en-XA");
    for _ in 0..3 {
        ed.pass_shapes(size, Vec::new());
    }
    let strip = regia_editor::theme::dock_style(&ed.ctx.global_style())
        .tab_bar
        .height;
    let scrolled_tab = |c: &regia_editor::a11y_audit::ClippedText| {
        (c.clip.height() - strip).abs() < 1.0
            && c.bounds.top() >= c.clip.top() - 0.5
            && c.bounds.bottom() <= c.clip.bottom() + 0.5
    };
    let mut found: Vec<String> = Vec::new();
    for panel in regia_editor::editor_layout::BUILT_IN_PANELS {
        ed.shell.open_panel(*panel);
        let mut shapes = Vec::new();
        for _ in 0..3 {
            shapes = ed.pass_shapes(size, Vec::new());
        }
        for c in regia_editor::a11y_audit::clipped_text(&shapes, 0.5) {
            if scrolled_tab(&c) || scrolls_into_view(&mut ed, size, &c) {
                continue;
            }
            let line = format!("{}: {:?} in {:?}: {}", panel.id(), c.bounds, c.clip, c.text);
            if !found.contains(&line) {
                found.push(line);
            }
        }
    }
    assert_eq!(regia_editor::l10n::language(), "en-XA");
    assert!(
        found.is_empty(),
        "{} clipped text run(s) under en-XA:\n{}",
        found.len(),
        found.join("\n")
    );
}

/// Spec 126 § 9.2, § 14: under `ar-XB`, Inspector rows place the label column to the right of the
/// value column, and hovering an Inspector field label anchors its tooltip to the right edge of the
/// label (`RectAlign::BOTTOM_END`, extending leftward instead of rightward).
#[test]
fn rtl_inspector_mirrors_columns_and_anchors_tooltips() {
    let size = egui::vec2(1600.0, 1000.0);
    let mut ed = Editor::new("l10n_rtl_inspector", false);
    let entity = ed
        .world()
        .spawn((
            regia_scene::prelude::Name::new("Hero"),
            regia_scene::transform::Transform::from_translation(regia_core::math::Vec3::new(1.25, 2.5, 3.75)),
        ))
        .id();
    ed.world()
        .get_resource_or_insert_with(regia_editor::selection::Selection::default)
        .select_only(&[entity]);
    ed.shell.open_panel(regia_editor::shell::Panel::Inspector);

    // LTR baseline: `translation` sits left of its `1.25` value widget.
    ed.pass_shapes_at(size, Vec::new(), Some(0.0));
    let ltr = collect_texts(&ed.pass_shapes_at(size, Vec::new(), Some(0.1)));
    let ltr_label = ltr
        .iter()
        .find(|(t, _)| t == "translation")
        .map(|(_, r)| *r)
        .unwrap_or_else(|| panic!("LTR `translation` label not found: {ltr:?}"));
    let ltr_val = ltr
        .iter()
        .find(|(t, r)| t == "1.25" && (r.center().y - ltr_label.center().y).abs() < 24.0)
        .map(|(_, r)| *r)
        .unwrap_or_else(|| panic!("LTR `1.25` value not found near {ltr_label:?}: {ltr:?}"));
    assert!(
        ltr_label.center().x < ltr_val.center().x,
        "LTR: label ({ltr_label:?}) left of value ({ltr_val:?})"
    );

    // Switch to ar-XB (RTL): `translation` label sits RIGHT of its `1.25` value widget.
    ed.call("editor.set_language", json!({ "language": "ar-XB" }))
        .expect("set_language ar-XB");
    ed.pass_shapes_at(size, Vec::new(), Some(0.2));
    let rtl = collect_texts(&ed.pass_shapes_at(size, Vec::new(), Some(0.3)));
    let rtl_label = rtl
        .iter()
        .find(|(t, _)| t == "translation")
        .map(|(_, r)| *r)
        .unwrap_or_else(|| panic!("RTL `translation` label not found: {rtl:?}"));
    let rtl_val = rtl
        .iter()
        .find(|(t, r)| t == "1.25" && (r.center().y - rtl_label.center().y).abs() < 24.0)
        .map(|(_, r)| *r)
        .unwrap_or_else(|| panic!("RTL `1.25` value not found near {rtl_label:?}: {rtl:?}"));
    assert!(
        rtl_label.center().x > rtl_val.center().x,
        "RTL: label ({rtl_label:?}) must sit right of value ({rtl_val:?})"
    );
    assert_eq!(regia_editor::l10n::popup_align(), egui::RectAlign::BOTTOM_END);

    // Hover the RTL field label and keep the pointer still past `tooltip_delay` (0.5 s), then
    // verify the tooltip anchors to the label's right edge (`RectAlign::BOTTOM_END`).
    ed.pass_shapes_at(
        size,
        vec![egui::Event::PointerMoved(rtl_label.center())],
        Some(0.4),
    );
    ed.pass_shapes_at(size, Vec::new(), Some(1.2));
    let hovered = collect_texts(&ed.pass_shapes_at(size, Vec::new(), Some(1.3)));
    let tip = hovered
        .iter()
        .find(|(t, _)| t.contains("editor.set_property"))
        .map(|(_, r)| *r)
        .unwrap_or_else(|| panic!("RTL tooltip for `translation` did not appear: {hovered:?}"));
    assert!(
        tip.right() <= rtl_label.right() + 16.0,
        "RTL tooltip ({tip:?}) must anchor to the label's right edge ({rtl_label:?}), not extend past it"
    );
}

/// The text runs of the row labeled `label`, left to right, each with its bounds and clip
/// rectangle: every run in the label's panel on the label's line.
fn row_runs(shapes: &[egui::epaint::ClippedShape], label: &str) -> Vec<(String, egui::Rect, egui::Rect)> {
    let mut runs: Vec<(String, egui::Rect, egui::Rect)> = shapes
        .iter()
        .flat_map(|clipped| {
            collect_texts(std::slice::from_ref(clipped))
                .into_iter()
                .map(|(text, rect)| (text, rect, clipped.clip_rect))
        })
        .collect();
    let Some((_, line, pane)) = runs.iter().find(|(text, _, _)| text == label).cloned() else {
        return Vec::new();
    };
    runs.retain(|(_, rect, clip)| *clip == pane && (rect.center().y - line.center().y).abs() < 8.0);
    runs.sort_by(|a, b| a.1.left().total_cmp(&b.1.left()));
    runs
}

/// The Inspector's button rows wrap, so they do not stretch the panel past its pane, and the
/// three rows of a Transform show whole in the default layout, in both reading directions: no text
/// of a row is cut at the pane's edge or drawn over its neighbor.
#[test]
fn inspector_vector_lanes_stay_inside_the_pane() {
    let size = egui::vec2(1600.0, 1000.0);
    let mut ed = Editor::new("l10n_inspector_lanes", false);
    let entity = ed
        .world()
        .spawn((
            regia_scene::prelude::Name::new("Hero"),
            regia_scene::transform::Transform::from_translation(regia_core::math::Vec3::new(1.25, 2.5, 3.75)),
        ))
        .id();
    ed.world()
        .get_resource_or_insert_with(regia_editor::selection::Selection::default)
        .select_only(&[entity]);
    ed.shell.open_panel(regia_editor::shell::Panel::Inspector);
    for language in ["en", "ar-XB"] {
        ed.call("editor.set_language", json!({ "language": language }))
            .expect("set_language");
        let mut shapes = Vec::new();
        for _ in 0..4 {
            shapes = ed.pass_shapes(size, Vec::new());
        }
        for (label, values) in [
            ("translation", ["1.25", "2.50", "3.75"]),
            ("rotation", ["rx", "ry", "rz"]),
            ("scale", ["1.00", "1.00", "1.00"]),
        ] {
            let row = row_runs(&shapes, label);
            let drawn: Vec<&str> = row
                .iter()
                .map(|(text, _, _)| text.trim())
                .filter(|text| values.contains(text))
                .collect();
            assert_eq!(drawn, values, "{language}: the lanes of {label}: {row:?}");
            for (text, rect, clip) in &row {
                assert!(
                    rect.left() >= clip.left() - 0.5 && rect.right() <= clip.right() + 0.5,
                    "{language}: `{text}` of {label} is cut at the pane's edge: {row:?}"
                );
            }
            for pair in row.windows(2) {
                assert!(
                    pair[0].1.right() <= pair[1].1.left() + 0.5,
                    "{language}: `{}` of {label} is drawn over `{}`: {row:?}",
                    pair[0].0,
                    pair[1].0
                );
            }
        }
    }
}

/// The narrowest a docked pane gets by dragging its separator: egui_dock keeps each side of a split
/// at least `SeparatorStyle::extra` points wide, and the editor keeps that default.
const NARROWEST_DOCK_PANE: f32 = 175.0;

/// Wheels the scroll area under the first run `label` until that run sits at the top of its clip
/// rectangle (or the area stops moving), letting each scroll settle; the shapes of the last pass.
fn scroll_run_to_top(ed: &mut Editor, size: egui::Vec2, label: &str) -> Vec<egui::epaint::ClippedShape> {
    let wheel = |dy: f32| egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(0.0, dy),
        phase: egui::TouchPhase::Move,
        modifiers: egui::Modifiers::NONE,
    };
    let find = |shapes: &[egui::epaint::ClippedShape]| {
        shapes.iter().find_map(|clipped| {
            collect_texts(std::slice::from_ref(clipped))
                .into_iter()
                .find(|(text, _)| text == label)
                .map(|(_, rect)| (rect, clipped.clip_rect))
        })
    };
    let mut shapes = ed.pass_shapes(size, Vec::new());
    let mut last_top = f32::NAN;
    for _ in 0..8 {
        let Some((rect, clip)) = find(&shapes) else {
            break;
        };
        let need = rect.top() - clip.top() - 4.0;
        if need <= 0.5 || rect.top() == last_top {
            break;
        }
        last_top = rect.top();
        // Over the label column, clear of the value fields.
        let at = egui::pos2(clip.left() + 4.0, clip.center().y);
        ed.pass_shapes(size, vec![egui::Event::PointerMoved(at)]);
        ed.pass_shapes(size, vec![egui::Event::PointerMoved(at), wheel(-need)]);
        for _ in 0..30 {
            ed.pass_shapes(size, Vec::new());
        }
        ed.pass_shapes(size, vec![egui::Event::PointerGone]);
        shapes = ed.pass_shapes(size, Vec::new());
    }
    shapes
}

/// A Transform's three rows show whole in a narrow Inspector: at 1280x800 (the pane is about 240
/// points wide) and in a window where the Inspector's dock leaf is at the narrowest a separator
/// drag leaves it, in both reading directions, every lane's prefix and number lies inside the pane
/// and no two overlap. Rows that stack their lanes make the Transform taller than the pane shows,
/// so the Inspector is scrolled to put the Transform's first row at its top.
#[test]
fn inspector_transform_rows_fit_a_narrow_inspector() {
    let mut ed = Editor::new("l10n_inspector_narrow", false);
    let entity = ed
        .world()
        .spawn((
            regia_scene::prelude::Name::new("Hero"),
            regia_scene::transform::Transform::from_translation(regia_core::math::Vec3::new(1.25, 2.5, 3.75)),
        ))
        .id();
    ed.world()
        .get_resource_or_insert_with(regia_editor::selection::Selection::default)
        .select_only(&[entity]);
    ed.shell.open_panel(regia_editor::shell::Panel::Inspector);
    // The default layout gives the Inspector 0.24 of the 0.83 the Outliner leaves: 880 points of
    // window put its leaf at the dock's minimum.
    for (size, narrowest) in [
        (egui::vec2(1280.0, 800.0), false),
        (egui::vec2(880.0, 700.0), true),
    ] {
        for language in ["en", "ar-XB"] {
            ed.call("editor.set_language", json!({ "language": language }))
                .expect("set_language");
            for _ in 0..4 {
                ed.pass_shapes(size, Vec::new());
            }
            let shapes = scroll_run_to_top(&mut ed, size, "translation");
            let runs: Vec<(String, egui::Rect, egui::Rect)> = shapes
                .iter()
                .flat_map(|clipped| {
                    collect_texts(std::slice::from_ref(clipped))
                        .into_iter()
                        .map(|(text, rect)| (text, rect, clipped.clip_rect))
                })
                .collect();
            let Some((_, _, pane)) = runs.iter().find(|(text, _, _)| text == "translation").cloned() else {
                panic!("{language} at {size:?}: the Inspector draws no translation row");
            };
            if narrowest {
                assert!(
                    pane.width() <= NARROWEST_DOCK_PANE,
                    "{language}: the Inspector is {} points wide, wider than the narrowest dock pane",
                    pane.width()
                );
            }
            let lanes = ["x", "y", "z", "rx", "ry", "rz", "1.25", "2.50", "3.75", "1.00"];
            let drawn: Vec<&(String, egui::Rect, egui::Rect)> = runs
                .iter()
                .filter(|(text, _, clip)| *clip == pane && lanes.contains(&text.trim()))
                .collect();
            for (lane, count) in [
                ("x", 2),
                ("y", 2),
                ("z", 2),
                ("rx", 1),
                ("ry", 1),
                ("rz", 1),
                ("1.25", 1),
                ("2.50", 1),
                ("3.75", 1),
                ("1.00", 3),
            ] {
                let found = drawn.iter().filter(|(text, _, _)| text.trim() == lane).count();
                assert_eq!(
                    found, count,
                    "{language} at {size:?}: `{lane}` is drawn {found} times in the Inspector: {drawn:?}"
                );
            }
            for (text, rect, _) in &drawn {
                assert!(
                    pane.expand(0.5).contains_rect(*rect),
                    "{language} at {size:?}: `{text}` leaves the {:?} pane: {rect:?}",
                    pane.size()
                );
            }
            for (index, (text, rect, _)) in drawn.iter().enumerate() {
                for (other, other_rect, _) in &drawn[index + 1..] {
                    assert!(
                        !rect.shrink(0.5).intersects(other_rect.shrink(0.5)),
                        "{language} at {size:?}: `{text}` {rect:?} is drawn over `{other}` {other_rect:?}"
                    );
                }
            }
        }
    }
}

/// Removes every bracketed `[…]` span (a pseudo-localized message, placeables included) from
/// `text`; what is left was not resolved through the editor catalog.
fn outside_brackets(text: &str) -> String {
    let mut depth = 0usize;
    let mut out = String::new();
    for c in text.chars() {
        match c {
            '[' => depth += 1,
            ']' if depth > 0 => depth -= 1,
            c if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

/// Every string literal on a source line of `dir` (recursively) that ends with a
/// `// l10n: verbatim` comment: the tokens spec § 3.2 keeps as written (units, file extensions,
/// API names, key names).
fn verbatim_literals(dir: &std::path::Path) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(verbatim_literals(&path));
        } else if path.extension().is_some_and(|e| e == "rs") {
            let Ok(source) = std::fs::read_to_string(&path) else {
                continue;
            };
            for line in source
                .lines()
                .filter(|l| l.trim_end().ends_with("// l10n: verbatim"))
            {
                out.extend(string_literals(line));
            }
        }
    }
    out
}

/// The contents of each plain `"…"` string literal on `line` (escapes kept as the next char).
fn string_literals(line: &str) -> Vec<String> {
    let code = line
        .rsplit_once("// l10n: verbatim")
        .map_or(line, |(code, _)| code);
    let mut out = Vec::new();
    let mut chars = code.chars();
    let mut current: Option<String> = None;
    while let Some(c) = chars.next() {
        match (&mut current, c) {
            (None, '"') => current = Some(String::new()),
            (None, '\'') => {
                // Skip a char literal so a `'"'` does not open a string.
                let rest: String = chars.clone().take(3).collect();
                if rest.starts_with('\\') {
                    chars.nth(2);
                } else if rest.chars().nth(1) == Some('\'') {
                    chars.nth(1);
                }
            }
            (Some(s), '\\') => {
                if let Some(next) = chars.next() {
                    s.push(next);
                }
            }
            (Some(_), '"') => out.extend(current.take()),
            (Some(s), c) => s.push(c),
            (None, _) => {}
        }
    }
    out
}

/// Whether `rest` holds no ASCII letter once the `// l10n: verbatim` tokens (longest first) are
/// taken out of it. A one-character token (`V`, `M`) only covers a run that is exactly that token,
/// so a lone key name never hides a word.
fn only_verbatim(rest: &str, verbatim: &[String]) -> bool {
    let mut left = rest.to_owned();
    for token in verbatim {
        if token.chars().count() > 1 {
            left = left.replace(token.as_str(), " ");
        } else {
            // A one-letter token (`s`, `m`, `R`) only counts as a whole word: as a substring it
            // would take letters out of any English word.
            left = left
                .split(' ')
                .map(|word| if word == token { "" } else { word })
                .collect::<Vec<_>>()
                .join(" ");
        }
    }
    !left.chars().any(|c| c.is_ascii_alphabetic())
}

/// Whether every worded part of `rest` is a path or a file name (holds `/` or `.`): project data
/// such as `assets/levels/main.level.ron` (spec § 3.2 item 3).
fn only_paths(rest: &str) -> bool {
    rest.split_whitespace()
        .filter(|word| word.chars().any(|c| c.is_ascii_alphabetic()))
        .all(|word| {
            let word = word.trim_matches(|c: char| !c.is_alphanumeric());
            word.contains('/') || word.contains('.')
        })
}

/// `text` lowercased with `_` read as a space (`cloud_coverage` and `Cloud Coverage` match).
fn normalized(text: &str) -> String {
    text.trim().replace('_', " ").to_lowercase()
}

/// Every type, field and variant name of the world's type registry, [`normalized`]: data the
/// inspector-style panels draw as they read it (spec § 3.2 item 3).
fn reflected_names(world: &World) -> std::collections::BTreeSet<String> {
    use regia_ecs::reflect::{AppTypeRegistry, TypeInfo};
    let mut out = std::collections::BTreeSet::new();
    let Some(registry) = world.get_resource::<AppTypeRegistry>() else {
        return out;
    };
    let registry = registry.read();
    for registration in registry.iter() {
        let info = registration.type_info();
        out.insert(normalized(info.type_path_table().short_path()));
        match info {
            TypeInfo::Struct(s) => out.extend(s.field_names().iter().map(|f| normalized(f))),
            TypeInfo::Enum(e) => out.extend(e.variant_names().iter().map(|v| normalized(v))),
            _ => {}
        }
    }
    out
}

/// Spec 126 § 13.5: with every built-in panel drawn under `en-XA`, no text run holds an ASCII letter
/// outside the pseudo brackets (plain English that skipped the catalog), unless it is data the level
/// holds (entity names, reflected type/field/variant names, mixer buses, paths, file names) or is
/// made only of `// l10n: verbatim` tokens.
#[test]
fn pseudo_locale_leaves_no_plain_text() {
    let size = egui::vec2(1920.0, 1080.0);
    let mut verbatim = verbatim_literals(&PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src"));
    verbatim.retain(|v| !v.trim().is_empty());
    verbatim.iter_mut().for_each(|v| *v = v.trim().to_owned());
    verbatim.sort();
    verbatim.dedup();
    // Longest first, so a token is removed before a shorter one inside it.
    verbatim.sort_by_key(|v| std::cmp::Reverse(v.chars().count()));
    let mut ed = Editor::new("l10n_pseudo_leak", false);
    ed.pass_shapes(size, Vec::new());
    let reflected = reflected_names(ed.world());
    ed.call("editor.set_language", json!({ "language": "en-XA" }))
        .expect("set_language en-XA");
    for _ in 0..3 {
        ed.pass_shapes(size, Vec::new());
    }
    let mut drawn: Vec<(&'static str, String, String)> = Vec::new();
    for panel in regia_editor::editor_layout::BUILT_IN_PANELS {
        ed.shell.open_panel(*panel);
        let mut shapes = Vec::new();
        for _ in 0..3 {
            shapes = ed.pass_shapes(size, Vec::new());
        }
        for (text, _) in collect_texts(&shapes) {
            let rest = outside_brackets(&text).trim().to_owned();
            if rest.chars().any(|c| c.is_ascii_alphabetic()) {
                drawn.push((panel.id(), text, rest));
            }
        }
    }
    // Entity names, and the project's mixer buses once the mixer panel has drawn, are project data
    // (spec § 3.2 item 3).
    let mut data: Vec<String> = {
        let world = ed.world();
        let mut query = world.query::<&Name>();
        query.iter(world).map(|n| n.as_str().to_owned()).collect()
    };
    if let Some(mixer) = ed
        .world()
        .get_resource::<regia_editor::audio_mixer_panel::AudioMixerPanel>()
    {
        data.extend(mixer.buses().iter().map(|b| b.name.clone()));
    }
    // A notification's source is the poster's panel id (spec § 3.2 item 2), drawn beside its text.
    if let Some(center) = ed
        .world()
        .get_resource::<regia_editor::notifications::Notifications>()
    {
        data.extend(center.history().map(|n| n.source.clone()));
    }
    // The built-in demo rig's joint names are skeleton data the animation panels list.
    data.extend(
        regia_editor::anim::demo_rig::skeleton()
            .joint_names
            .iter()
            .cloned(),
    );
    // The demo clips' names are clip data the animation panels list.
    data.extend(
        regia_editor::anim::demo_rig::clips()
            .iter()
            .map(|clip| clip.name.clone()),
    );
    // A fracture's effect tag is an asset id the panel edits in a text field.
    data.push(regia_asset_pipeline::fracture_cook::FractureCookSettings::default().fx_tag);
    // Material surface slots are pin ids of the material format (spec § 3.2 item 2).
    data.extend(
        regia_matgraph::format::SurfaceOutputs::SLOTS
            .iter()
            .map(|slot| (*slot).to_owned()),
    );
    // A render profile's name is the string project files store (spec § 3.2 item 2).
    data.extend(
        regia_render::RenderProfilePreset::ALL
            .iter()
            .map(|preset| preset.name().to_owned()),
    );
    // Data and verbatim tokens are taken out of a run together, longest first: a run is allowed
    // only when nothing worded is left.
    let mut tokens: Vec<String> = data
        .iter()
        .map(|d| d.trim().to_owned())
        .filter(|d| !d.is_empty())
        .chain(verbatim.iter().cloned())
        .collect();
    tokens.sort();
    tokens.dedup();
    tokens.sort_by_key(|t| std::cmp::Reverse(t.chars().count()));
    let mut leaks: Vec<String> = Vec::new();
    for (panel, text, rest) in &drawn {
        let rest = rest.as_str();
        let allowed =
            reflected.contains(&normalized(rest)) || only_verbatim(rest, &tokens) || only_paths(rest);
        let line = format!("{panel}: {text:?}");
        if !allowed && !leaks.contains(&line) {
            leaks.push(line);
        }
    }
    assert_eq!(regia_editor::l10n::language(), "en-XA");
    assert!(
        leaks.is_empty(),
        "{} plain text run(s) drawn under en-XA (each is a site that skips the catalog):\n{}",
        leaks.len(),
        leaks.join("\n")
    );
}

/// One side panel drawn as the dock draws a tab body: inside a scroll area over both axes, with the
/// tab body's margin.
type SidePanel = (&'static str, fn(&mut egui::Ui, &mut World));

/// The default layout's side panels.
const SIDE_PANELS: [SidePanel; 2] = [
    ("outliner", regia_editor::outliner::outliner_panel),
    ("inspector", regia_editor::inspector::inspector_panel),
];

/// Draws `panel` in a tab body as wide as the dock's narrowest pane and tall enough to show every
/// row, and returns what leaves the pane sideways: the text runs its left or right edge cuts, and
/// the width of the contents when they need a horizontal scroll bar (a widget wholly past the edge
/// draws no text, so only the width shows it).
fn sideways_overflow(ed: &mut Editor, panel: SidePanel) -> Vec<String> {
    let dock = regia_editor::theme::dock_style(&ed.ctx.global_style());
    // A separator drag leaves a side `extra` points, half the separator included.
    let width = dock.separator.extra - dock.separator.width * 0.5;
    let margin = dock.tab.tab_body.inner_margin;
    let body = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 3000.0));
    let mut found = Vec::new();
    // The first passes size the rows; the last one is measured.
    for pass in 0..4 {
        found.clear();
        let raw = egui::RawInput {
            screen_rect: Some(body),
            ..Default::default()
        };
        let app = &mut ed.app;
        let mut content = 0.0;
        let mut output = ed.ctx.run_ui(raw, |ui| {
            let mut ui = ui.new_child(
                egui::UiBuilder::new()
                    .id_salt(("narrow-side-panel", panel.0))
                    .max_rect(body),
            );
            let shown = egui::ScrollArea::both().show(&mut ui, |ui| {
                egui::Frame::new().inner_margin(margin).show(ui, |ui| {
                    ui.expand_to_include_rect(ui.available_rect_before_wrap());
                    (panel.1)(ui, app.world_mut());
                });
            });
            content = shown.content_size.x;
        });
        output.textures_delta.clear();
        if pass < 3 {
            continue;
        }
        if content > width + 0.5 {
            found.push(format!("the contents are {content} points wide"));
        }
        for clipped in &output.shapes {
            let clip = clipped.clip_rect;
            for (text, rect) in collect_texts(std::slice::from_ref(clipped)) {
                if rect.left() < clip.left() - 0.5 || rect.right() > clip.right() + 0.5 {
                    found.push(format!(
                        "`{text}` spans {}..{} in {}..{}",
                        rect.left(),
                        rect.right(),
                        clip.left(),
                        clip.right()
                    ));
                }
            }
        }
    }
    found
}

/// Both side panels fit the narrowest pane a separator drag leaves in every shipped language, and
/// in the pseudo-locale whose text is longer than any catalog's: nothing is cut at the pane's left
/// or right edge and nothing needs a horizontal scroll bar. The states cover each label the panels
/// show: no selection, one entity, several entities, the history list, a malformed search, and an
/// asset's card.
/// The failure lists every offender by language, panel and state.
#[test]
fn side_panels_fit_their_minimum_width_in_every_language() {
    let mut ed = Editor::new("l10n_side_panel_width", false);
    // The shell's passes install the editor's theme and fonts.
    for _ in 0..2 {
        ed.pass_shapes(egui::vec2(1280.0, 800.0), Vec::new());
    }
    let extra = regia_editor::theme::dock_style(&ed.ctx.global_style())
        .separator
        .extra;
    assert_eq!(extra, NARROWEST_DOCK_PANE, "the dock's minimum pane width");
    let entities: Vec<Entity> = ["Hero", "Lamp", "Crate"]
        .into_iter()
        .map(|name| {
            ed.world()
                .spawn((
                    regia_scene::prelude::Name::new(name),
                    regia_scene::transform::Transform::default(),
                ))
                .id()
        })
        .collect();
    // An undoable edit shows the Outliner's undo count.
    ed.call("editor.create_entity", json!({ "kind": "cuboid" }))
        .expect("create_entity");
    let filter = egui::Id::new(regia_editor::panel_instances::OUTLINER_FILTER_KEY);
    let mut languages: Vec<&str> = regia_editor::l10n::SHIPPED_CATALOGS
        .iter()
        .map(|(tag, _)| *tag)
        .collect();
    languages.push("en-XA");
    let mut offenders = Vec::new();
    for language in languages {
        ed.call("editor.set_language", json!({ "language": language }))
            .expect("set_language");
        // The request applies at the start of the next pass.
        ed.pass_shapes(egui::vec2(1280.0, 800.0), Vec::new());
        assert_eq!(regia_editor::l10n::language(), language);
        for (state, selected, history, query) in [
            ("nothing selected", 0, false, ""),
            ("one entity", 1, false, ""),
            ("several entities", 3, false, ""),
            ("history open", 1, true, ""),
            ("malformed search", 1, false, "Light.intensity>"),
            ("an asset", 0, false, ""),
        ] {
            ed.world()
                .get_resource_or_insert_with(regia_editor::selection::Selection::default)
                .select_only(&entities[..selected]);
            let asset = (state == "an asset").then(|| "textures/rock.png".to_owned());
            ed.world()
                .insert_resource(regia_editor::selection::InspectedAsset(asset));
            ed.world()
                .get_resource_or_insert_with(regia_editor::command_palette::PaletteFavorites::default)
                .history_open = history;
            ed.ctx.data_mut(|d| d.insert_temp(filter, query.to_owned()));
            for panel in SIDE_PANELS {
                for problem in sideways_overflow(&mut ed, panel) {
                    offenders.push(format!("{language}: {}, {state}: {problem}", panel.0));
                }
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "{} side panel label(s) leave the narrowest pane:\n{}",
        offenders.len(),
        offenders.join("\n")
    );
}
