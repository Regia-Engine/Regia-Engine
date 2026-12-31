// SPDX-License-Identifier: MPL-2.0
//! The project browser's tags, thumbnails, search and keyboard path (ADR-7856,
//! `book/agents/project-browser.md`). CPU only.
//!
//! - Tags are stored in a sidecar (`recent_projects_meta.ron`); the recent list itself is unchanged.
//! - A tag chip and the `tag:` search term filter the list; the agent answers the same filter.
//! - Each row shows its thumbnail source, path, last opened and engine version.
//! - Up, Down and Enter operate the list; a click selects a row and a double click opens it; every
//!   control has a spoken name; Remove from list leaves the project folder alone.
//! - The selected project's column runs, renames and duplicates it; Scan folder lists the projects
//!   under a folder (ADR-16115).
//! - A project whose folder is gone stays listed as missing; a pinned project stays on top; the
//!   Settings dialog shown before any project opens writes the user preferences (ADR-13622).

use std::path::{Path, PathBuf};

use egui::{Event, Key, Modifiers, Pos2, Rect, vec2};
use regia_ecs::prelude::World;
use regia_editor::project::{self, BrowserAction, ProjectBrowserState};
use serde_json::{Value, json};

fn call(method: &str, params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    let (_, handler) = regia_editor::agent_ext::all_methods()
        .into_iter()
        .find(|(schema, _)| schema.name == method)
        .unwrap_or_else(|| panic!("{method} is installed"));
    handler(&mut World::new(), &params)
}

fn reason(err: &regia_agent::protocol::RpcError) -> String {
    err.data
        .as_ref()
        .and_then(|d| d.get("reason").or_else(|| d.get("code")))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn make_project(parent: &Path, name: &str) -> PathBuf {
    let root = parent.join(name);
    std::fs::create_dir_all(&root).expect("root");
    std::fs::write(root.join("Regia.toml"), format!("[project]\nname = \"{name}\"\n")).expect("manifest");
    root
}

/// Three recent projects (alpha, beta, gamma; gamma newest) under a fresh recent file.
fn three_projects(label: &str) -> (PathBuf, Vec<PathBuf>) {
    let dir = regia_test_utils::unique_temp_dir(label);
    project::set_recent_file_for_tests(dir.join("config/recent_projects.txt"));
    let roots: Vec<PathBuf> = ["alpha", "beta", "gamma"]
        .iter()
        .map(|name| make_project(&dir, name))
        .collect();
    for root in &roots {
        project::remember_recent(root);
    }
    (dir, roots)
}

struct Harness {
    ctx: egui::Context,
    time: f64,
    state: ProjectBrowserState,
    texts: Vec<String>,
    rects: Vec<(String, Rect)>,
    /// The window height in points.
    height: f32,
}

impl Harness {
    fn new() -> Self {
        Self {
            ctx: egui::Context::default(),
            time: 0.0,
            state: ProjectBrowserState {
                parent: String::new(),
                ..Default::default()
            },
            texts: Vec::new(),
            rects: Vec::new(),
            height: 2400.0,
        }
    }

    /// Where `text` is drawn, when it is.
    fn rect_of(&self, text: &str) -> Option<Rect> {
        self.rects.iter().find(|(t, _)| t == text).map(|(_, r)| *r)
    }

    fn frame(&mut self, events: Vec<Event>) -> Option<BrowserAction> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, Rect)>) {
            match shape {
                egui::Shape::Text(text) => out.push((
                    text.galley.text().to_owned(),
                    Rect::from_min_size(text.pos, text.galley.size()),
                )),
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, out)),
                _ => {}
            }
        }
        self.time += 0.05;
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1200.0, self.height))),
            events,
            time: Some(self.time),
            ..Default::default()
        };
        let mut action = None;
        let state = &mut self.state;
        let mut output = self.ctx.run_ui(raw, |ui| {
            if let Some(a) = project::browser_panel(ui, state) {
                action = Some(a);
            }
        });
        output.textures_delta.clear();
        let mut found = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut found);
        }
        self.rects = found.clone();
        self.texts = found.into_iter().map(|(t, _)| t).collect();
        action
    }

    fn drawn(&self, text: &str) -> bool {
        self.texts.iter().any(|t| t == text)
    }

    fn key(&mut self, key: Key) -> Option<BrowserAction> {
        let event = |pressed| Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        let down = self.frame(vec![event(true)]);
        let up = self.frame(vec![event(false)]);
        down.or(up)
    }

    fn click(&mut self, text: &str) -> Option<BrowserAction> {
        self.frame(vec![]);
        self.frame(vec![]);
        let at = self
            .rects
            .iter()
            .find(|(t, _)| t == text)
            .map(|(_, r)| r.center())
            .unwrap_or_else(|| panic!("`{text}` is drawn; drawn: {:?}", self.texts));
        let button = |pressed| Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        self.frame(vec![Event::PointerMoved(at)]);
        let a = self.frame(vec![button(true)]);
        let b = self.frame(vec![button(false)]);
        let c = self.frame(vec![]);
        a.or(b).or(c)
    }

    /// Two quick clicks on `text`, inside egui's double-click window. The leftmost copy is the
    /// list row's: a selected project's name and path are drawn again in the action column.
    fn double_click(&mut self, text: &str) -> Option<BrowserAction> {
        // A click less than twice the double-click delay before the pair would make its second
        // click a triple click, which is not a double click; the input clock moves past it.
        self.time += 1.0;
        self.frame(vec![]);
        self.frame(vec![]);
        let at = self
            .rects
            .iter()
            .filter(|(t, _)| t == text)
            .map(|(_, r)| *r)
            .min_by(|a, b| a.min.x.total_cmp(&b.min.x))
            .map(|r| r.center())
            .unwrap_or_else(|| panic!("`{text}` is drawn; drawn: {:?}", self.texts));
        let button = |pressed| Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        self.frame(vec![Event::PointerMoved(at)]);
        let mut action = None;
        for pressed in [true, false, true, false] {
            action = action.or(self.frame(vec![button(pressed)]));
        }
        action.or(self.frame(vec![]))
    }
}

#[test]
fn tags_are_kept_in_a_sidecar_and_the_recent_list_is_unchanged() {
    let (dir, roots) = three_projects("pb-sidecar");
    let list_before =
        std::fs::read_to_string(project::recent_file().expect("the recent list file")).expect("list");
    let set = call(
        "editor.recent_projects_edit",
        json!({ "path": roots[0].display().to_string(), "tags": ["Mobile", " prototype ", "mobile", "two words"] }),
    )
    .expect("tags");
    assert_eq!(
        set["tags"],
        json!(["mobile", "prototype", "two-words"]),
        "normalized, deduplicated, sorted"
    );
    assert_eq!(
        std::fs::read_to_string(project::recent_file().expect("the recent list file")).expect("list"),
        list_before,
        "recent_projects.txt keeps its shape"
    );
    let sidecar = std::fs::read_to_string(
        project::recent_file()
            .expect("the recent list file")
            .with_file_name("recent_projects_meta.ron"),
    )
    .expect("the sidecar");
    assert!(
        sidecar.contains("mobile") && sidecar.contains("version"),
        "{sidecar}"
    );
    let listed = call("editor.recent_projects", json!({})).expect("list");
    let entries = listed["entries"].as_array().expect("entries");
    assert_eq!(entries.len(), 3);
    let alpha = entries.iter().find(|e| e["name"] == "alpha").expect("alpha");
    assert_eq!(alpha["tags"], json!(["mobile", "prototype", "two-words"]));
    assert_eq!(
        alpha["engine_version"],
        regia_core::engine_version::CURRENT.to_string()
    );
    assert!(
        alpha["last_opened"].as_u64().is_some_and(|t| t > 1_700_000_000),
        "{alpha}"
    );
    assert_eq!(listed["tags"], json!(["mobile", "prototype", "two-words"]));
    // A newer sidecar is read as empty and never overwritten.
    let newer = "(version: 99, projects: {})";
    std::fs::write(
        project::recent_file()
            .expect("the recent list file")
            .with_file_name("recent_projects_meta.ron"),
        newer,
    )
    .expect("newer");
    let err = call(
        "editor.recent_projects_edit",
        json!({ "path": roots[1].display().to_string(), "tags": ["x"] }),
    )
    .expect_err("unsupported");
    assert_eq!(reason(&err), "recent_meta_unsupported");
    assert_eq!(
        std::fs::read_to_string(
            project::recent_file()
                .expect("the recent list file")
                .with_file_name("recent_projects_meta.ron")
        )
        .expect("kept"),
        newer
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_agent_filters_by_tag_and_by_search_like_the_browser() {
    let (dir, roots) = three_projects("pb-filter");
    for (root, tags) in [
        (&roots[0], json!(["mobile"])),
        (&roots[2], json!(["mobile", "demo"])),
    ] {
        call(
            "editor.recent_projects_edit",
            json!({ "path": root.display().to_string(), "tags": tags }),
        )
        .expect("tag");
    }
    let names = |params: Value| -> Vec<String> {
        call("editor.recent_projects", params).expect("list")["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .filter_map(|e| e["name"].as_str().map(str::to_owned))
            .collect()
    };
    assert_eq!(names(json!({})), ["gamma", "beta", "alpha"], "newest first");
    assert_eq!(names(json!({ "tag": "mobile" })), ["gamma", "alpha"]);
    assert_eq!(names(json!({ "query": "tag:demo" })), ["gamma"]);
    assert_eq!(
        names(json!({ "query": "TAG:mobile alp" })),
        ["alpha"],
        "words and tag terms together"
    );
    assert_eq!(
        names(json!({ "query": "tag:demo", "tag": "mobile" })),
        ["gamma"],
        "both must hold"
    );
    assert_eq!(names(json!({ "query": "beta" })), ["beta"]);
    assert!(names(json!({ "tag": "nothing" })).is_empty());
    let bad = call("editor.recent_projects", json!({ "query": 3 })).expect_err("type");
    assert_eq!(bad.code, regia_agent::protocol::INVALID_PARAMS);
    let too_long = call(
        "editor.recent_projects_edit",
        json!({ "path": roots[1].display().to_string(), "tags": ["x".repeat(40)] }),
    )
    .expect_err("long tag");
    assert_eq!(reason(&too_long), "recent_tag_invalid");
    let stranger = call(
        "editor.recent_projects_edit",
        json!({ "path": dir.join("elsewhere").display().to_string(), "tags": ["x"] }),
    )
    .expect_err("not listed");
    assert_eq!(reason(&stranger), "recent_not_found");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_tag_chip_and_the_search_box_filter_the_drawn_list() {
    let (dir, roots) = three_projects("pb-chips");
    call(
        "editor.recent_projects_edit",
        json!({ "path": roots[1].display().to_string(), "tags": ["demo"] }),
    )
    .expect("tag");
    let mut ui = Harness::new();
    ui.frame(vec![]);
    ui.frame(vec![]);
    for root in &roots {
        assert!(
            ui.drawn(&root.display().to_string()),
            "{root:?} listed: {:?}",
            ui.texts
        );
    }
    assert!(ui.drawn("#demo"), "the chip for the tag in use: {:?}", ui.texts);
    ui.click("#demo");
    ui.frame(vec![]);
    assert!(ui.drawn(&roots[1].display().to_string()));
    assert!(!ui.drawn(&roots[0].display().to_string()), "alpha lacks the tag");
    assert!(!ui.drawn(&roots[2].display().to_string()), "gamma lacks the tag");
    // Clicking the chip again clears the filter.
    ui.click("#demo");
    ui.frame(vec![]);
    assert!(ui.drawn(&roots[0].display().to_string()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn up_down_enter_open_a_project_without_the_mouse() {
    let (dir, roots) = three_projects("pb-keys");
    let mut ui = Harness::new();
    ui.frame(vec![]);
    ui.frame(vec![]);
    assert_eq!(
        ui.key(Key::Enter),
        None,
        "nothing highlighted yet: Enter does nothing"
    );
    ui.key(Key::ArrowDown);
    ui.key(Key::ArrowDown);
    // The list is newest first: gamma, beta, alpha. Two Downs highlight beta.
    assert_eq!(ui.key(Key::Enter), Some(BrowserAction::Open(roots[1].clone())));
    ui.key(Key::ArrowUp);
    assert_eq!(ui.key(Key::Enter), Some(BrowserAction::Open(roots[2].clone())));
    for _ in 0..5 {
        ui.key(Key::ArrowDown);
    }
    assert_eq!(
        ui.key(Key::Enter),
        Some(BrowserAction::Open(roots[0].clone())),
        "the highlight stops at the last row"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_click_selects_a_row_and_a_double_click_opens_it() {
    let (dir, roots) = three_projects("pb-click");
    let mut ui = Harness::new();
    ui.frame(vec![]);
    ui.frame(vec![]);
    assert!(!ui.drawn("Run"), "no action column before a selection");
    let path = roots[0].display().to_string();
    assert_eq!(ui.click(&path), None, "one click only selects");
    ui.frame(vec![]);
    for label in [
        "Open",
        "Run",
        "Rename",
        "Duplicate",
        "Remove from list",
        "Manage tags",
    ] {
        assert!(ui.drawn(label), "{label} in the action column: {:?}", ui.texts);
    }
    // The row's path is shortened in the middle once the action column narrows the list, so
    // the double click lands on the row's name.
    assert_eq!(
        ui.double_click("alpha"),
        Some(BrowserAction::Open(roots[0].clone()))
    );
    assert_eq!(ui.click("Open"), Some(BrowserAction::Open(roots[0].clone())));
    assert_eq!(ui.click("Run"), Some(BrowserAction::Run(roots[0].clone())));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn remove_from_list_forgets_the_project_but_not_its_folder() {
    let (dir, roots) = three_projects("pb-remove");
    call(
        "editor.recent_projects_edit",
        json!({ "path": roots[0].display().to_string(), "tags": ["old"] }),
    )
    .expect("tag");
    let removed = call(
        "editor.recent_projects_edit",
        json!({ "path": roots[0].display().to_string(), "remove": true }),
    )
    .expect("remove");
    assert_eq!(removed["removed"], true);
    let listed = call("editor.recent_projects", json!({})).expect("list");
    assert_eq!(listed["entries"].as_array().expect("entries").len(), 2);
    assert_eq!(listed["tags"], json!([]), "its tags went with it");
    assert!(roots[0].join("Regia.toml").is_file(), "the folder is untouched");
    let again = call(
        "editor.recent_projects_edit",
        json!({ "path": roots[0].display().to_string(), "remove": true }),
    )
    .expect_err("already gone");
    assert_eq!(reason(&again), "recent_not_found");
    let both = call(
        "editor.recent_projects_edit",
        json!({ "path": roots[1].display().to_string(), "remove": true, "tags": [] }),
    )
    .expect_err("both");
    assert_eq!(both.code, regia_agent::protocol::INVALID_PARAMS);

    // The same through the panel: the button removes the row.
    let mut ui = Harness::new();
    ui.frame(vec![]);
    ui.frame(vec![]);
    assert!(ui.drawn(&roots[1].display().to_string()));
    // Select gamma; its column's button removes it.
    ui.click(&roots[2].display().to_string());
    ui.click("Remove from list");
    ui.frame(vec![]);
    assert!(
        !ui.drawn(&roots[2].display().to_string()),
        "gamma is off the list: {:?}",
        ui.texts
    );
    assert!(ui.drawn(&roots[1].display().to_string()));
    assert!(roots[2].join("Regia.toml").is_file());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_tag_editor_adds_a_tag_from_the_keyboard() {
    let (dir, roots) = three_projects("pb-tag-edit");
    let mut ui = Harness::new();
    ui.frame(vec![]);
    ui.frame(vec![]);
    // Highlight gamma (the first row): its tag field appears.
    ui.key(Key::ArrowDown);
    ui.frame(vec![]);
    assert!(
        ui.texts.iter().any(|t| t == "Add tag"),
        "the tag editor of the highlighted row: {:?}",
        ui.texts
    );
    let typed = Event::Text("shipping".into());
    ui.click("Add a tag");
    ui.frame(vec![typed]);
    ui.click("Add tag");
    ui.frame(vec![]);
    let listed = call("editor.recent_projects", json!({ "tag": "shipping" })).expect("list");
    assert_eq!(
        listed["projects"],
        json!([roots[2].display().to_string()]),
        "{listed}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_row_shows_its_thumbnail_source_date_and_engine_version() {
    let (dir, roots) = three_projects("pb-thumb");
    let entries = regia_editor::recent_meta::entries();
    assert!(entries.iter().all(|e| e.thumbnail.is_none()), "no picture yet");
    // The project icon wins; the manifest's `icon` key names it.
    let rgba: Vec<u8> = [200u8, 40, 40, 255].repeat(8 * 8);
    let mut png = Vec::new();
    {
        use image::ImageEncoder as _;
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(&rgba, 8, 8, image::ExtendedColorType::Rgba8)
            .expect("png");
    }
    std::fs::write(roots[0].join("icon.png"), &png).expect("icon");
    assert_eq!(
        regia_editor::recent_meta::thumbnail_source(&roots[0]),
        Some(roots[0].join("icon.png"))
    );
    // Without an icon the saved viewport capture is the picture.
    let saved =
        regia_editor::recent_meta::save_viewport_thumbnail(&roots[1], 256, 128, &[90u8; 256 * 128 * 4])
            .expect("save capture");
    assert!(saved.is_file());
    assert_eq!(
        regia_editor::recent_meta::thumbnail_source(&roots[1]),
        Some(saved.clone())
    );
    let size = image::image_dimensions(&saved).expect("dimensions");
    assert_eq!(size, (128, 64), "aspect kept inside the 128 px box");
    assert!(
        regia_editor::recent_meta::save_viewport_thumbnail(&roots[1], 4, 4, &[0; 3]).is_err(),
        "a picture whose bytes do not match its size is refused"
    );
    // An icon key may not leave the project.
    std::fs::write(
        roots[2].join("Regia.toml"),
        "[project]\nname = \"gamma\"\nicon = \"../beta/icon.png\"\n",
    )
    .expect("manifest");
    std::fs::write(roots[1].join("icon.png"), &png).expect("icon");
    assert_eq!(regia_editor::recent_meta::thumbnail_source(&roots[2]), None);
    // The panel draws the date and the version for every opened project.
    let mut ui = Harness::new();
    ui.frame(vec![]);
    ui.frame(vec![]);
    let version = regia_core::engine_version::CURRENT.to_string();
    assert!(
        ui.texts
            .iter()
            .any(|t| t.starts_with("Last opened 20") && t.contains(&format!("Engine {version}"))),
        "{:?}",
        ui.texts
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn every_browser_widget_has_a_spoken_name() {
    let (dir, roots) = three_projects("pb-a11y");
    call(
        "editor.recent_projects_edit",
        json!({ "path": roots[2].display().to_string(), "tags": ["demo"] }),
    )
    .expect("tag");
    let mut ui = Harness::new();
    ui.frame(vec![]);
    ui.key(Key::ArrowDown);
    ui.ctx.enable_accesskit();
    let mut update = None;
    for _ in 0..3 {
        ui.time += 0.05;
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 2400.0))),
            time: Some(ui.time),
            ..Default::default()
        };
        let state = &mut ui.state;
        let mut output = ui.ctx.run_ui(raw, |ui| {
            project::browser_panel(ui, state);
        });
        output.textures_delta.clear();
        update = output.platform_output.accesskit_update;
    }
    let update = update.expect("accesskit is on");
    let names = regia_editor::a11y_audit::widget_names(&update);
    assert_eq!(
        regia_editor::a11y_audit::unnamed_widgets(&update),
        Vec::<String>::new(),
        "{names:?}"
    );
    for want in [
        "Search recent projects",
        "Filter by tag demo",
        "Remove tag demo from gamma",
        "Show gamma in file manager",
        "Remove gamma from the recent list",
        "New tag for gamma",
    ] {
        assert!(names.iter().any(|(_, n)| n == want), "{want} in {names:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dates_and_file_manager_command_are_pure() {
    use regia_editor::recent_meta::{file_manager_program, format_date};
    assert_eq!(format_date(0), "1970-01-01");
    assert_eq!(format_date(951_782_400), "2000-02-29", "a leap day");
    assert_eq!(format_date(1_700_000_000), "2023-11-14");
    assert_eq!(format_date(4_102_444_799), "2099-12-31");
    assert!(["xdg-open", "explorer", "open"].contains(&file_manager_program()));
}

/// A torn or mistyped sidecar is never saved over. Opening a project,
/// a tag edit and Remove from list leave its bytes as they are (the writers refuse with
/// `recent_meta_unreadable`); the browser still lists the projects, without tags.
#[test]
fn a_corrupt_sidecar_is_never_overwritten() {
    let (dir, roots) = three_projects("pb-corrupt");
    call(
        "editor.recent_projects_edit",
        json!({ "path": roots[0].display().to_string(), "tags": ["mobile"] }),
    )
    .expect("tag");
    let sidecar = project::recent_file()
        .expect("the recent list file")
        .with_file_name("recent_projects_meta.ron");
    let list = project::recent_file().expect("the recent list file");
    let torn = "(version: 1, projects: {\n    \"/home/me/forest\": (tags: [\"demo\"";
    std::fs::write(&sidecar, torn).expect("torn sidecar");

    project::remember_recent(&roots[1]);
    assert_eq!(
        std::fs::read_to_string(&sidecar).expect("sidecar"),
        torn,
        "opening a project keeps the sidecar"
    );
    let list_before = std::fs::read(&list).expect("list");

    let err = call(
        "editor.recent_projects_edit",
        json!({ "path": roots[0].display().to_string(), "tags": ["x"] }),
    )
    .expect_err("tags over an unreadable sidecar");
    assert_eq!(reason(&err), "recent_meta_unreadable", "{err:?}");
    assert_eq!(
        std::fs::read_to_string(&sidecar).expect("sidecar"),
        torn,
        "set_tags keeps it"
    );

    let err = call(
        "editor.recent_projects_edit",
        json!({ "path": roots[2].display().to_string(), "remove": true }),
    )
    .expect_err("remove over an unreadable sidecar");
    assert_eq!(reason(&err), "recent_meta_unreadable", "{err:?}");
    assert_eq!(
        std::fs::read_to_string(&sidecar).expect("sidecar"),
        torn,
        "remove keeps it"
    );
    assert_eq!(
        std::fs::read(&list).expect("list"),
        list_before,
        "a refused remove leaves the recent list too"
    );

    let listed = call("editor.recent_projects", json!({})).expect("the list still reads");
    assert_eq!(listed["entries"].as_array().map(Vec::len), Some(3), "{listed}");
    assert_eq!(listed["tags"], json!([]), "{listed}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// When the sidecar is unreadable, `remember_recent` does not know which entries are pinned and
/// keeps the reordered list uncapped instead of evicting pinned projects past the unpinned cap.
#[test]
fn a_corrupt_sidecar_keeps_pinned_projects_past_the_cap() {
    let (dir, roots) = three_projects("pb-corrupt-pin");
    call(
        "editor.recent_projects_edit",
        json!({ "path": roots[0].display().to_string(), "pinned": true }),
    )
    .expect("pin oldest");
    let more: Vec<PathBuf> = (0..10)
        .map(|i| make_project(&dir, &format!("extra-{i}")))
        .collect();
    for root in &more {
        project::remember_recent(root);
    }
    let sidecar = project::recent_file()
        .expect("the recent list file")
        .with_file_name("recent_projects_meta.ron");
    let torn = "(version: 1, projects: {\n    \"/home/me/forest\": (pinned: tru";
    std::fs::write(&sidecar, torn).expect("torn sidecar");

    project::remember_recent(&more[0]);
    let raw_list =
        std::fs::read_to_string(project::recent_file().expect("the recent list file")).expect("recent list");
    assert!(
        raw_list
            .lines()
            .any(|line| line == roots[0].display().to_string()),
        "pinned project must survive remember_recent with a torn sidecar:\n{raw_list}"
    );
    assert_eq!(
        std::fs::read_to_string(&sidecar).expect("sidecar"),
        torn,
        "torn sidecar stays untouched"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------------------------
// Missing projects, pins and first-run quick settings
// ---------------------------------------------------------------------------------------------

fn entry_of<'a>(listed: &'a Value, root: &Path) -> Option<&'a Value> {
    listed["entries"]
        .as_array()?
        .iter()
        .find(|e| e["path"] == json!(root.display().to_string()))
}

/// A project whose folder was deleted stays on the list marked missing: its row says so, it does
/// not open, and Remove missing projects (or Remove from list) takes it off.
#[test]
fn a_deleted_project_folder_shows_as_missing_and_can_be_removed() {
    let (dir, roots) = three_projects("pb-missing");
    std::fs::remove_dir_all(&roots[0]).expect("delete alpha's folder");
    let listed = call("editor.recent_projects", json!({})).expect("list");
    let alpha = entry_of(&listed, &roots[0]).unwrap_or_else(|| panic!("alpha is still listed: {listed}"));
    assert_eq!(alpha["missing"], true, "{listed}");
    assert_eq!(entry_of(&listed, &roots[1]).expect("beta")["missing"], false);
    assert!(
        !project::load_recents().contains(&roots[0]),
        "the openable list still leaves it out"
    );

    // The panel marks the row, and neither its path nor Enter opens it.
    let mut ui = Harness::new();
    ui.frame(vec![]);
    ui.frame(vec![]);
    assert!(ui.drawn("Missing"), "{:?}", ui.texts);
    assert!(ui.drawn("Remove missing projects"), "{:?}", ui.texts);
    assert_eq!(
        ui.double_click(&roots[0].display().to_string()),
        None,
        "a missing project does not open"
    );
    assert!(
        ui.drawn("This project's folder is gone. Remove it from the list, or restore the folder."),
        "{:?}",
        ui.texts
    );
    for _ in 0..3 {
        ui.key(Key::ArrowDown);
    }
    assert_eq!(ui.key(Key::Enter), None, "Enter on a missing row opens nothing");

    // Remove missing projects clears it and leaves the others.
    ui.click("Remove missing projects");
    ui.frame(vec![]);
    assert!(!ui.drawn("Missing"), "{:?}", ui.texts);
    let listed = call("editor.recent_projects", json!({})).expect("list");
    assert!(entry_of(&listed, &roots[0]).is_none(), "{listed}");
    assert_eq!(listed["entries"].as_array().map(Vec::len), Some(2), "{listed}");

    // The agent's Remove from list works on a missing project too.
    std::fs::remove_dir_all(&roots[1]).expect("delete beta's folder");
    let removed = call(
        "editor.recent_projects_edit",
        json!({ "path": roots[1].display().to_string(), "remove": true }),
    )
    .expect("remove a missing project");
    assert_eq!(removed["removed"], true);
    let listed = call("editor.recent_projects", json!({})).expect("list");
    assert_eq!(
        listed["projects"],
        json!([roots[2].display().to_string()]),
        "{listed}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A pinned project is listed first whatever was opened since, survives the recent-list cap, and
/// its pin is kept in the sidecar across sessions; the row's Pin button does the same.
#[test]
fn a_pinned_project_stays_on_top_and_the_pin_persists() {
    let (dir, roots) = three_projects("pb-pin");
    let pinned = call(
        "editor.recent_projects_edit",
        json!({ "path": roots[0].display().to_string(), "pinned": true }),
    )
    .expect("pin alpha");
    assert_eq!(pinned["pinned"], true, "{pinned}");
    let path = |root: &PathBuf| root.display().to_string();
    let listed = call("editor.recent_projects", json!({})).expect("list");
    assert_eq!(
        listed["projects"],
        json!([path(&roots[0]), path(&roots[2]), path(&roots[1])]),
        "pinned first, then newest first"
    );
    assert_eq!(listed["entries"][0]["pinned"], true);
    assert_eq!(listed["entries"][1]["pinned"], false);

    // Opening other projects never pushes it down or off the list.
    project::remember_recent(&roots[1]);
    let more: Vec<PathBuf> = (0..12)
        .map(|i| make_project(&dir, &format!("more-{i}")))
        .collect();
    for root in &more {
        project::remember_recent(root);
    }
    let listed = call("editor.recent_projects", json!({})).expect("list");
    assert_eq!(listed["projects"][0], json!(path(&roots[0])), "{listed}");
    assert_eq!(listed["entries"][0]["pinned"], true);
    let sidecar = std::fs::read_to_string(
        project::recent_file()
            .expect("the recent list file")
            .with_file_name("recent_projects_meta.ron"),
    )
    .expect("sidecar");
    assert!(sidecar.contains("pinned: true"), "{sidecar}");

    // The column's Pin button, on the newest unpinned project.
    let mut ui = Harness::new();
    ui.frame(vec![]);
    ui.frame(vec![]);
    ui.click(&path(&roots[0]));
    assert!(
        ui.drawn("Unpin"),
        "a pinned selection offers Unpin: {:?}",
        ui.texts
    );
    ui.click(&path(&more[11]));
    ui.click("Pin");
    ui.frame(vec![]);
    assert!(ui.drawn("Unpin"), "{:?}", ui.texts);
    let listed = call("editor.recent_projects", json!({})).expect("list");
    let pins: Vec<&Value> = listed["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .filter(|e| e["pinned"] == true)
        .collect();
    assert_eq!(pins.len(), 2, "{listed}");
    // Both pinned projects sit above the unpinned ones, newest first within the pinned group.
    assert_eq!(listed["projects"][0], json!(path(&more[11])), "{listed}");
    assert_eq!(listed["projects"][1], json!(path(&roots[0])), "{listed}");

    // Unpinned, alpha goes back to its place by date while more-11 stays pinned on top.
    call(
        "editor.recent_projects_edit",
        json!({ "path": path(&roots[0]), "pinned": false }),
    )
    .expect("unpin");
    let listed = call("editor.recent_projects", json!({})).expect("list");
    assert_eq!(listed["projects"][0], json!(path(&more[11])), "{listed}");
    assert_ne!(listed["projects"][1], json!(path(&roots[0])), "{listed}");
    assert_eq!(entry_of(&listed, &roots[0]).expect("alpha")["pinned"], false);
    let both = call(
        "editor.recent_projects_edit",
        json!({ "path": path(&roots[1]), "pinned": true, "remove": true }),
    )
    .expect_err("pin and remove");
    assert_eq!(both.code, regia_agent::protocol::INVALID_PARAMS);
    let bad = call(
        "editor.recent_projects_edit",
        json!({ "path": path(&roots[1]), "pinned": "yes" }),
    )
    .expect_err("not a boolean");
    assert_eq!(bad.code, regia_agent::protocol::INVALID_PARAMS);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Draws the browser with the editor world, as the shell does.
struct WorldHarness {
    ctx: egui::Context,
    time: f64,
    state: ProjectBrowserState,
    world: World,
    rects: Vec<(String, Rect)>,
    /// The window height in points.
    height: f32,
}

impl WorldHarness {
    fn new(world: World) -> Self {
        Self {
            ctx: egui::Context::default(),
            time: 0.0,
            state: ProjectBrowserState {
                parent: String::new(),
                ..Default::default()
            },
            world,
            rects: Vec::new(),
            height: 2400.0,
        }
    }

    fn frame(&mut self, events: Vec<Event>) {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, Rect)>) {
            match shape {
                egui::Shape::Text(text) => out.push((
                    text.galley.text().to_owned(),
                    Rect::from_min_size(text.pos, text.galley.size()),
                )),
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, out)),
                _ => {}
            }
        }
        self.time += 0.05;
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1200.0, self.height))),
            events,
            time: Some(self.time),
            ..Default::default()
        };
        let (state, world) = (&mut self.state, &mut self.world);
        let mut output = self.ctx.run_ui(raw, |ui| {
            project::browser_panel_with_world(ui, state, world);
        });
        output.textures_delta.clear();
        let mut found = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut found);
        }
        self.rects = found;
    }

    fn drawn(&self, text: &str) -> bool {
        self.rects.iter().any(|(t, _)| t == text)
    }

    fn click(&mut self, text: &str) {
        self.frame(vec![]);
        let at = self
            .rects
            .iter()
            .find(|(t, _)| t == text)
            .map(|(_, r)| r.center())
            .unwrap_or_else(|| {
                let drawn: Vec<&String> = self.rects.iter().map(|(t, _)| t).collect();
                panic!("`{text}` is drawn; drawn: {drawn:?}")
            });
        let button = |pressed| Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        self.frame(vec![Event::PointerMoved(at)]);
        self.frame(vec![button(true)]);
        self.frame(vec![button(false)]);
        self.frame(vec![]);
    }
}

/// Before any project opens, the browser's Settings dialog offers language, theme, UI scale and
/// default layout; on a first run (no preferences file yet) it opens by itself. A choice is written
/// to the user preferences at once and applied in the same frame.
#[test]
fn first_run_quick_settings_save_to_prefs_and_apply_at_once() {
    use regia_editor::editor_prefs::{AppearanceBase, EditorConfigPaths, EditorPreferences};
    let dir = regia_test_utils::unique_temp_dir("pb-quick");
    project::set_recent_file_for_tests(dir.join("config/recent_projects.txt"));
    let config = dir.join("config");
    let mut world = World::new();
    world.insert_resource(EditorConfigPaths::at(&config));
    let prefs_file = EditorConfigPaths::at(&config).prefs_file().expect("prefs file");
    assert!(!prefs_file.exists(), "a first run");

    let mut ui = WorldHarness::new(world);
    ui.frame(vec![]);
    ui.frame(vec![]);
    for label in [
        "Quick settings",
        "Language",
        "Theme",
        "UI scale",
        "Default layout",
    ] {
        assert!(ui.drawn(label), "{label} on a first run");
    }

    ui.click("Paper");
    let prefs = ui.world.resource::<EditorPreferences>();
    assert_eq!(prefs.text("appearance.theme"), "paper");
    let paper = regia_editor::theme::builtin_editor_theme("paper")
        .expect("paper")
        .0;
    assert_eq!(
        ui.world.resource::<AppearanceBase>().0,
        paper,
        "the theme applies at once"
    );
    let saved = std::fs::read_to_string(&prefs_file).expect("written to the user preferences");
    assert!(saved.contains("paper"), "{saved}");

    ui.click("125%");
    assert_eq!(
        ui.world
            .resource::<EditorPreferences>()
            .float("appearance.ui_scale"),
        1.25
    );
    assert!(
        (ui.ctx.zoom_factor() - 1.25).abs() < 1e-6,
        "the scale applies at once"
    );

    ui.click("Built-in layout");
    assert!(!ui.world.resource::<EditorPreferences>().bool("layout.restore"));

    let (_, german) = regia_editor::prefs_panel::language_choices(false)
        .into_iter()
        .find(|(value, _)| value == "de")
        .expect("German ships");
    let (_, system) = regia_editor::prefs_panel::language_choices(false)
        .into_iter()
        .next()
        .expect("system first");
    ui.click(&system);
    ui.click(&german);
    assert_eq!(
        ui.world
            .resource::<EditorPreferences>()
            .text("appearance.language"),
        "de"
    );

    // The next session reads the choices back, and the dialog waits for the Settings button.
    let saved = std::fs::read_to_string(&prefs_file).expect("prefs");
    for want in ["paper", "1.25", "layout.restore", "\"de\""] {
        assert!(saved.contains(want), "{want} in {saved}");
    }
    let mut world = World::new();
    world.insert_resource(EditorConfigPaths::at(&config));
    regia_editor::editor_prefs::load_prefs(&mut world);
    assert_eq!(
        world.resource::<EditorPreferences>().text("appearance.theme"),
        "paper"
    );
    let mut again = WorldHarness::new(world);
    again.frame(vec![]);
    again.frame(vec![]);
    assert!(!again.drawn("Default layout"), "closed once preferences exist");
    again.click("Settings");
    assert!(again.drawn("Quick settings"));
    assert!(again.drawn("Default layout"));
    again.click("Done");
    assert!(!again.drawn("Default layout"), "Done closes it");

    // Settings are not document edits: nothing went on an undo stack.
    assert!(
        again
            .world
            .get_resource::<regia_editor::command::UndoStack>()
            .is_none_or(|undo| undo.undo_depth() == 0),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Every quick-settings control has a spoken name.
#[test]
fn every_quick_settings_control_has_a_spoken_name() {
    let dir = regia_test_utils::unique_temp_dir("pb-quick-a11y");
    project::set_recent_file_for_tests(dir.join("config/recent_projects.txt"));
    let mut world = World::new();
    world.insert_resource(regia_editor::editor_prefs::EditorConfigPaths::at(
        dir.join("config"),
    ));
    let mut ui = WorldHarness::new(world);
    ui.ctx.enable_accesskit();
    let mut update = None;
    for _ in 0..3 {
        ui.time += 0.05;
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 2400.0))),
            time: Some(ui.time),
            ..Default::default()
        };
        let (state, world) = (&mut ui.state, &mut ui.world);
        let mut output = ui.ctx.run_ui(raw, |ui| {
            project::browser_panel_with_world(ui, state, world);
        });
        output.textures_delta.clear();
        update = output.platform_output.accesskit_update;
    }
    let update = update.expect("accesskit is on");
    let names = regia_editor::a11y_audit::widget_names(&update);
    assert_eq!(
        regia_editor::a11y_audit::unnamed_widgets(&update),
        Vec::<String>::new(),
        "{names:?}"
    );
    for want in [
        "Editor language",
        "Theme Paper",
        "UI scale 125%",
        "Default layout Built-in layout",
    ] {
        assert!(names.iter().any(|(_, n)| n == want), "{want} in {names:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// `count` existing projects `p00`, `p01`, … listed newest first in that order, written straight to
/// the recent file (opening them one by one would keep only the newest few unpinned ones).
fn many_projects(label: &str, count: usize) -> (PathBuf, Vec<PathBuf>) {
    let dir = regia_test_utils::unique_temp_dir(label);
    project::set_recent_file_for_tests(dir.join("config/recent_projects.txt"));
    let roots: Vec<PathBuf> = (0..count)
        .map(|i| make_project(&dir, &format!("p{i:02}")))
        .collect();
    std::fs::create_dir_all(dir.join("config")).expect("config");
    let body: String = roots.iter().map(|root| format!("{}\n", root.display())).collect();
    std::fs::write(project::recent_file().expect("the recent list file"), body).expect("the recent list");
    (dir, roots)
}

#[test]
fn a_long_recent_list_scrolls_under_a_fixed_toolbar() {
    let (dir, _roots) = many_projects("pb-scroll", 40);
    let mut ui = Harness::new();
    ui.height = 720.0;
    ui.frame(vec![]);
    ui.frame(vec![]);
    // The toolbar with New project and the search box is on screen however long the list is.
    let toolbar_bottom = |ui: &Harness| {
        let new = ui
            .rect_of("New project")
            .unwrap_or_else(|| panic!("New project is drawn: {:?}", ui.texts));
        let search = ui
            .rect_of("Search projects, or tag:name")
            .unwrap_or_else(|| panic!("the search box is drawn: {:?}", ui.texts));
        assert!(new.min.y >= 0.0 && search.min.y >= 0.0, "{new:?} {search:?}");
        new.max.y.max(search.max.y)
    };
    let top = toolbar_bottom(&ui);
    let first = ui.rect_of("p00").expect("the newest project is drawn");
    assert!(first.min.y >= top, "{first:?} below the toolbar at {top}");
    let visible = |ui: &Harness, text: &str| {
        let top = toolbar_bottom(ui);
        ui.rect_of(text)
            .is_some_and(|r| r.min.y >= top && r.max.y <= ui.height)
    };
    assert!(
        !visible(&ui, "p39"),
        "the 40th project is below the fold before scrolling"
    );
    // Scroll the list with the wheel until the last project shows.
    ui.frame(vec![Event::PointerMoved(first.center())]);
    let wheel = Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: vec2(0.0, -400.0),
        phase: egui::TouchPhase::Move,
        modifiers: Modifiers::NONE,
    };
    let mut reached = false;
    for _ in 0..80 {
        ui.frame(vec![wheel.clone()]);
        if visible(&ui, "p39") {
            reached = true;
            break;
        }
    }
    assert!(
        reached,
        "the 40th project is reachable by scrolling: {:?}",
        ui.texts
    );
    assert!(
        toolbar_bottom(&ui) <= ui.rect_of("p39").expect("p39").min.y,
        "the toolbar stays above the scrolled rows"
    );
    // The keyboard reaches it too: End of the list by Down steps, from the top.
    let mut ui = Harness::new();
    ui.height = 720.0;
    ui.frame(vec![]);
    for _ in 0..40 {
        ui.key(Key::ArrowDown);
    }
    ui.frame(vec![]);
    assert!(
        visible(&ui, "p39"),
        "Down scrolls the highlight into view: {:?}",
        ui.texts
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_list_of_only_missing_projects_offers_one_click_removal_of_list_and_metadata() {
    let (dir, roots) = three_projects("pb-all-missing");
    call(
        "editor.recent_projects_edit",
        json!({ "path": roots[1].display().to_string(), "tags": ["old"] }),
    )
    .expect("tags");
    for root in &roots {
        std::fs::remove_dir_all(root).expect("delete the project folder");
    }
    let mut ui = Harness::new();
    ui.frame(vec![]);
    assert!(
        ui.drawn("None of your recent projects exist anymore."),
        "{:?}",
        ui.texts
    );
    let notice = ui
        .rect_of("None of your recent projects exist anymore.")
        .expect("notice");
    let sweep = ui.rect_of("Remove missing projects").expect("the sweep button");
    let first_row = ui.rect_of("gamma").expect("the newest row");
    assert!(
        notice.max.y <= first_row.min.y && sweep.max.y <= first_row.min.y,
        "notice and button above the list"
    );
    ui.click("Remove missing projects");
    assert!(project::load_recent_list().is_empty());
    let meta = regia_editor::recent_meta::load_meta().expect("the sidecar reads");
    assert!(meta.projects.is_empty(), "{:?}", meta.projects);
    assert!(ui.drawn("No recent projects."), "{:?}", ui.texts);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn removing_missing_projects_keeps_the_rest_and_their_metadata() {
    let (dir, roots) = three_projects("pb-some-missing");
    for (root, tag) in roots.iter().zip(["a", "b", "c"]) {
        call(
            "editor.recent_projects_edit",
            json!({ "path": root.display().to_string(), "tags": [tag] }),
        )
        .expect("tags");
    }
    std::fs::remove_dir_all(&roots[1]).expect("delete beta");
    let mut ui = Harness::new();
    ui.frame(vec![]);
    assert!(
        ui.texts
            .iter()
            .any(|t| t.contains("1") && t.contains("of") && t.contains("no longer exist")),
        "{:?}",
        ui.texts
    );
    assert!(!ui.drawn("None of your recent projects exist anymore."));
    ui.click("Remove missing projects");
    assert_eq!(
        project::load_recent_list(),
        vec![roots[2].clone(), roots[0].clone()]
    );
    let meta = regia_editor::recent_meta::load_meta().expect("the sidecar reads");
    let keys: Vec<&String> = meta.projects.keys().collect();
    assert_eq!(
        keys.len(),
        2,
        "beta's tags went with it, the others kept theirs: {keys:?}"
    );
    assert!(!keys.iter().any(|k| k.ends_with("beta")), "{keys:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------------------------
// The Projects screen: empty state, New project dialog, Rename, Duplicate and Scan folder
// ---------------------------------------------------------------------------------------------

#[test]
fn an_empty_list_offers_new_project_and_import() {
    let dir = regia_test_utils::unique_temp_dir("pb-empty");
    project::set_recent_file_for_tests(dir.join("config/recent_projects.txt"));
    let mut ui = Harness::new();
    ui.frame(vec![]);
    ui.frame(vec![]);
    assert!(ui.drawn("No recent projects."), "{:?}", ui.texts);
    let news = ui.texts.iter().filter(|t| *t == "New project").count();
    assert_eq!(news, 2, "the toolbar's and the empty state's: {:?}", ui.texts);
    assert!(
        ui.texts.iter().filter(|t| *t == "Import").count() == 2,
        "{:?}",
        ui.texts
    );
    assert!(!ui.drawn("Create project"), "the dialog is closed");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_new_project_dialog_validates_inline_and_cancels() {
    let dir = regia_test_utils::unique_temp_dir("pb-new-dialog");
    project::set_recent_file_for_tests(dir.join("config/recent_projects.txt"));
    let mut ui = Harness::new();
    ui.state.parent = dir.display().to_string();
    ui.state.name = String::new();
    ui.click("New project");
    for label in ["Next", "Cancel", "Blank", "First Person", "Third Person"] {
        assert!(ui.drawn(label), "{label} on the template page: {:?}", ui.texts);
    }
    ui.click("More");
    ui.frame(vec![]);
    ui.click("Top Down");
    assert_eq!(ui.state.template, "top_down");
    ui.click("Next");
    ui.click("Next");
    ui.frame(vec![]);
    for label in ["Create project", "Back", "Cancel", "Browse…"] {
        assert!(ui.drawn(label), "{label} on the folder page: {:?}", ui.texts);
    }
    // No name yet: Create is disabled, without an error before anything was typed.
    assert!(!ui.drawn("Give the project a name."), "{:?}", ui.texts);
    assert_eq!(ui.click("Create project"), None);
    ui.state.name = "9 lives".into();
    ui.frame(vec![]);
    assert!(
        ui.drawn("Use letters, digits, spaces, dashes or underscores, starting with a letter."),
        "{:?}",
        ui.texts
    );
    assert!(ui.drawn("Create project"), "still open");
    // A taken folder is named before Create is pressed.
    std::fs::create_dir_all(dir.join("taken_game")).expect("taken");
    std::fs::write(dir.join("taken_game/file.txt"), "x").expect("file");
    ui.state.name = "Taken Game".into();
    ui.frame(vec![]);
    let taken = format!(
        "{} already exists and is not empty.",
        dir.join("taken_game").display()
    );
    assert!(ui.drawn(&taken), "{:?}", ui.texts);
    assert_eq!(ui.click("Create project"), None);
    // A good name creates with the chosen template.
    ui.state.name = "Fresh Game".into();
    assert_eq!(ui.click("Create project"), Some(BrowserAction::Create));
    ui.frame(vec![]);
    assert!(!ui.drawn("Create project"), "Create closes the dialog");
    // Cancel closes it without an action.
    ui.click("New project");
    ui.frame(vec![]);
    assert!(ui.drawn("Next"), "the dialog reopens on the template page");
    assert_eq!(ui.click("Cancel"), None);
    ui.frame(vec![]);
    assert!(!ui.drawn("Next") && !ui.drawn("Create project"), "{:?}", ui.texts);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rename_in_the_action_column_writes_the_manifest_name() {
    let (dir, roots) = three_projects("pb-rename");
    let mut ui = Harness::new();
    ui.click(&roots[1].display().to_string());
    ui.click("Rename");
    assert!(ui.drawn("Save name"), "{:?}", ui.texts);
    // The field opens with the current name and the keyboard; select it all and type the new one.
    ui.frame(vec![]);
    let select_all = Event::Key {
        key: Key::A,
        physical_key: Some(Key::A),
        pressed: true,
        repeat: false,
        modifiers: Modifiers::COMMAND,
    };
    ui.frame(vec![select_all, Event::Text("Better Beta".into())]);
    ui.click("Save name");
    ui.frame(vec![]);
    let listed = call("editor.recent_projects", json!({})).expect("list");
    let beta = entry_of(&listed, &roots[1]).expect("beta");
    assert_eq!(beta["name"], "Better Beta", "{listed}");
    let manifest = std::fs::read_to_string(roots[1].join("Regia.toml")).expect("manifest");
    assert!(manifest.contains("name = \"Better Beta\""), "{manifest}");
    assert!(!ui.drawn("Save name"), "the field closes on success");
    assert!(ui.drawn("Better Beta"), "{:?}", ui.texts);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_agent_renames_duplicates_and_scans() {
    let (dir, roots) = three_projects("pb-agent-edit");
    let path = |root: &Path| root.display().to_string();
    let renamed = call(
        "editor.recent_projects_edit",
        json!({ "path": path(&roots[0]), "rename": "  Alpha Prime " }),
    )
    .expect("rename");
    assert_eq!(renamed["name"], "Alpha Prime");
    let bad = call(
        "editor.recent_projects_edit",
        json!({ "path": path(&roots[0]), "rename": "" }),
    )
    .expect_err("empty name");
    assert_eq!(reason(&bad), "recent_rename_invalid");

    let copied = call(
        "editor.recent_projects_edit",
        json!({ "path": path(&roots[0]), "duplicate": true }),
    )
    .expect("duplicate");
    let copy = dir.join("alpha-copy");
    assert_eq!(copied["copy"], json!(path(&copy)), "{copied}");
    assert!(copy.join("Regia.toml").is_file());
    let listed = call("editor.recent_projects", json!({})).expect("list");
    assert_eq!(
        listed["projects"][0],
        json!(path(&copy)),
        "the copy is listed first: {listed}"
    );
    assert_eq!(listed["entries"][0]["name"], "Alpha Prime copy", "{listed}");
    let again = call(
        "editor.recent_projects_edit",
        json!({ "path": path(&roots[0]), "duplicate": true }),
    )
    .expect("second copy");
    assert_eq!(again["copy"], json!(path(&dir.join("alpha-copy-2"))));

    let shelf = dir.join("shelf");
    make_project(&shelf, "one");
    make_project(&shelf.join("nested"), "two");
    make_project(&shelf.join(".hidden"), "three");
    let scanned = call(
        "editor.recent_projects_edit",
        json!({ "path": path(&shelf), "scan": true }),
    )
    .expect("scan");
    assert_eq!(
        scanned["added"],
        json!([path(&shelf.join("nested/two")), path(&shelf.join("one"))]),
        "{scanned}"
    );
    let rescan = call(
        "editor.recent_projects_edit",
        json!({ "path": path(&shelf), "scan": true }),
    )
    .expect("rescan");
    assert_eq!(rescan["added"], json!([]), "listed ones are skipped");
    let not_dir = call(
        "editor.recent_projects_edit",
        json!({ "path": path(&dir.join("nowhere")), "scan": true }),
    )
    .expect_err("not a folder");
    assert_eq!(reason(&not_dir), "recent_scan_failed");
    let both = call(
        "editor.recent_projects_edit",
        json!({ "path": path(&roots[1]), "rename": "x", "duplicate": true }),
    )
    .expect_err("two edits");
    assert_eq!(both.code, regia_agent::protocol::INVALID_PARAMS);
    let stranger = call(
        "editor.recent_projects_edit",
        json!({ "path": path(&dir.join("elsewhere")), "duplicate": true }),
    )
    .expect_err("not listed");
    assert_eq!(reason(&stranger), "recent_not_found");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn duplicate_in_the_action_column_selects_the_copy() {
    let (dir, roots) = three_projects("pb-duplicate");
    let mut ui = Harness::new();
    ui.click(&roots[2].display().to_string());
    ui.click("Duplicate");
    ui.frame(vec![]);
    let copy = dir.join("gamma-copy");
    assert!(copy.join("Regia.toml").is_file());
    let banner = format!("Copied to {}", copy.display());
    assert!(ui.drawn(&banner), "{:?}", ui.texts);
    assert!(ui.drawn("gamma copy"), "the copy's name: {:?}", ui.texts);
    let _ = std::fs::remove_dir_all(&dir);
}
