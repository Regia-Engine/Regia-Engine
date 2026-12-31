// SPDX-License-Identifier: MPL-2.0
//! The New project wizard and the project-creation agent methods (`docs/specs/143` §§ 3.5, 3.7,
//! `book/agents/project-creation.md`). CPU only.
//!
//! - `project.templates` lists every descriptor with its thumbnail as an absolute path.
//! - `project.new` creates without opening and answers `{ root, crate_name, id, warnings, seat }`;
//!   `editor.new_project` takes the same params and opens the project.
//! - Each refused choice answers its spec 143 § 3.7 code in `data.code`.
//! - Every wizard control is classified in the agent-parity allowlist, none as `gap`.
//! - The wizard's pages carry the six choices into `Regia.toml`.

use std::path::{Path, PathBuf};

use egui::{Event, Modifiers, PointerButton, Pos2, Rect, vec2};
use regia_ecs::prelude::World;
use regia_editor::project::{self, BrowserAction, ProjectBrowserState, WizardPage};
use serde_json::{Value, json};

fn call_in(world: &mut World, method: &str, params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    let (_, handler) = regia_editor::agent_ext::all_methods()
        .into_iter()
        .find(|(schema, _)| schema.name == method)
        .unwrap_or_else(|| panic!("{method} is installed"));
    handler(world, &params)
}

fn call(method: &str, params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    call_in(&mut World::new(), method, params)
}

fn code(err: &regia_agent::protocol::RpcError) -> String {
    err.data
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn scratch(label: &str) -> PathBuf {
    let dir = regia_test_utils::unique_temp_dir(label);
    project::set_recent_file_for_tests(dir.join("recent.txt"));
    dir
}

fn manifest(root: &Path) -> toml::Value {
    let text = std::fs::read_to_string(root.join("Regia.toml")).expect("Regia.toml");
    toml::from_str(&text).expect("Regia.toml parses")
}

#[test]
fn project_templates_returns_absolute_thumbnail_paths() {
    let out = call("project.templates", json!({})).expect("project.templates");
    let templates = out["templates"].as_array().expect("templates");
    let ids: Vec<&str> = templates.iter().filter_map(|t| t["id"].as_str()).collect();
    assert_eq!(ids.len(), regia_templates::TEMPLATE_IDS.len(), "{ids:?}");
    for id in regia_templates::TEMPLATE_IDS {
        assert!(ids.contains(id), "{id} listed: {ids:?}");
    }
    let engine = PathBuf::from(
        out["engine"]
            .as_str()
            .expect("tests run inside the engine checkout"),
    );
    for template in templates {
        let thumbnail = PathBuf::from(template["thumbnail"].as_str().expect("thumbnail path"));
        assert!(thumbnail.is_absolute(), "{}", thumbnail.display());
        assert!(thumbnail.starts_with(&engine), "{}", thumbnail.display());
        assert_eq!(
            template["thumbnail_exists"],
            json!(thumbnail.is_file()),
            "{template}"
        );
        assert!(
            template["gameplay"].is_array() && template["platforms"].is_array(),
            "{template}"
        );
    }
    let quick = templates.iter().find(|t| t["id"] == "quick").expect("quick");
    assert_eq!(quick["editor"], json!(false), "quick is command-line only");
    let fp = templates
        .iter()
        .find(|t| t["id"] == "first_person")
        .expect("first_person");
    assert_eq!(fp["starter_default"], json!("core"));
    assert_eq!(fp["dimension"], json!("3d"));
}

#[test]
fn project_new_creates_without_opening() {
    let dir = scratch("gswiz-project-new");
    let mut world = World::new();
    let out = call_in(
        &mut world,
        "project.new",
        json!({
            "name": "Agent Game",
            "path": dir.display().to_string(),
            "template": "first_person",
            "gameplay": "rust",
            "starter": false,
            "platforms": ["linux", "android"],
            "seat": "drive",
        }),
    )
    .expect("project.new");
    let root = PathBuf::from(out["root"].as_str().expect("root"));
    assert_eq!(out["crate_name"], json!("agent_game"));
    assert_eq!(out["id"], json!("com.regiaengine.agent_game"));
    assert_eq!(out["seat"], json!("drive"));
    assert!(out["warnings"].is_array(), "{out}");
    let toml = manifest(&root);
    assert_eq!(toml["agent"]["seat"].as_str(), Some("drive"));
    assert_eq!(toml["project"]["gameplay"].as_str(), Some("rust"));
    assert_eq!(toml["platforms"]["android"]["enabled"].as_bool(), Some(true));
    assert_eq!(toml["platforms"]["windows"]["enabled"].as_bool(), Some(false));
    assert!(toml.get("starter").is_none(), "starter off: {toml}");
    assert!(
        world
            .get_resource::<regia_editor::agent_ext::EditorProject>()
            .is_none(),
        "project.new does not open the project"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn project_new_gameplay_unavailable() {
    let dir = scratch("gswiz-gameplay");
    for template in ["blank", "first_person", "third_person", "top_down", "net_game"] {
        let err = call(
            "project.new",
            json!({ "name": "Visual Game", "path": dir.display().to_string(), "template": template, "gameplay": "visual" }),
        )
        .expect_err("every template is Rust-only");
        assert_eq!(code(&err), "gameplay_unavailable", "{template}: {err:?}");
    }
    assert!(!dir.join("visual_game").exists(), "nothing is written");
    let _ = std::fs::remove_dir_all(&dir);
}

/// One refusal per spec 143 § 3.7 code, through both methods.
#[test]
fn project_new_answers_each_error_code() {
    let dir = scratch("gswiz-codes");
    let path = dir.display().to_string();
    std::fs::create_dir_all(dir.join("taken_game")).expect("taken");
    std::fs::write(dir.join("taken_game").join("notes.txt"), "kept").expect("taken");
    let cases = [
        (
            json!({ "name": "A", "path": path, "template": "platformer" }),
            "template_not_found",
        ),
        (
            json!({ "name": "A", "path": path, "template": "quick" }),
            "template_unavailable",
        ),
        (json!({ "name": "!!!", "path": path }), "name_invalid"),
        (json!({ "name": "", "path": path }), "name_invalid"),
        (json!({ "name": "Taken Game", "path": path }), "target_exists"),
        (
            json!({ "name": "A", "path": path, "template": "first_person", "starter": "no_such_pack" }),
            "starter_pack_missing",
        ),
        (
            json!({ "name": "A", "path": path, "gameplay": "visual" }),
            "gameplay_unavailable",
        ),
        (
            json!({ "name": "A", "path": path, "gameplay": "spreadsheet" }),
            "gameplay_unavailable",
        ),
        (
            json!({ "name": "A", "path": path, "platforms": "linux,amiga" }),
            "platform_unknown",
        ),
        (
            json!({ "name": "A", "path": path, "seat": "pilot" }),
            "seat_invalid",
        ),
    ];
    for method in ["project.new", "editor.new_project"] {
        for (params, want) in &cases {
            let err = call(method, params.clone()).expect_err(want);
            assert_eq!(code(&err), *want, "{method} {params}: {err:?}");
            assert!(!err.message.is_empty());
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn editor_new_project_opens_the_project() {
    let dir = scratch("gswiz-editor-new");
    let mut world = World::new();
    let out = call_in(
        &mut world,
        "editor.new_project",
        json!({ "name": "Opened Game", "path": dir.display().to_string(), "template": "net_game", "seat": "off" }),
    )
    .expect("editor.new_project");
    let root = PathBuf::from(out["root"].as_str().expect("root"));
    assert_eq!(out["seat"], json!("off"));
    assert_eq!(out["crate_name"], json!("opened_game"));
    assert!(out.get("warning").is_some(), "{out}");
    let open = world
        .get_resource::<regia_editor::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone())
        .expect("the project is open");
    assert_eq!(open, root);
    assert_eq!(manifest(&root)["agent"]["seat"].as_str(), Some("off"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Every control `project.rs` draws is in the agent-parity allowlist, and none is a `gap`: the
/// wizard's choices are `editor.new_project` / `project.new` params, its page buttons and filters
/// are view-only, Browse is an OS dialog.
#[test]
fn wizard_controls_classified() {
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    let sites: Vec<_> = regia_editor::agent_parity::scan_sites(&src)
        .expect("scan")
        .into_iter()
        .filter(|site| site.file == "project.rs")
        .collect();
    assert!(
        sites.len() >= 12,
        "the wizard's controls are scanned: {}",
        sites.len()
    );
    let allow = regia_editor::agent_parity::allowlist().expect("allowlist");
    let rows: Vec<_> = allow.iter().filter(|row| row.file == "project.rs").collect();
    for site in &sites {
        let row = rows
            .iter()
            .find(|row| row.text == site.text)
            .unwrap_or_else(|| panic!("project.rs:{} `{}` is in the allowlist", site.line, site.text));
        assert_ne!(
            row.class,
            regia_editor::agent_parity::SiteClass::Gap,
            "project.rs `{}` has an agent path or is view-only",
            site.text
        );
    }
}

/// Feeds frames to the browser and clicks widgets by their drawn text.
struct Harness {
    ctx: egui::Context,
    time: f64,
    texts: Vec<(String, Rect)>,
    state: ProjectBrowserState,
}

impl Harness {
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
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 1600.0))),
            events,
            time: Some(self.time),
            ..Default::default()
        };
        let mut action = None;
        let state = &mut self.state;
        let mut output = self
            .ctx
            .run_ui(raw, |ui| action = project::browser_panel(ui, state));
        output.textures_delta.clear();
        self.texts.clear();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut self.texts);
        }
        action
    }

    fn key(&mut self, key: egui::Key) {
        let press = |pressed| Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        self.frame(vec![press(true)]);
        self.frame(vec![press(false)]);
    }

    fn click(&mut self, label: &str) -> Option<BrowserAction> {
        self.frame(vec![]);
        let at = self
            .texts
            .iter()
            .find(|(text, _)| text == label)
            .map(|(_, rect)| rect.center())
            .unwrap_or_else(|| {
                let drawn: Vec<&str> = self.texts.iter().map(|(t, _)| t.as_str()).collect();
                panic!("`{label}` is drawn: {drawn:?}")
            });
        let button = |pressed| Event::PointerButton {
            pos: at,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        self.frame(vec![Event::PointerMoved(at)]);
        self.frame(vec![button(true)]);
        let action = self.frame(vec![button(false)]);
        self.frame(vec![]).or(action)
    }
}

#[test]
fn the_wizard_pages_carry_the_choices_into_the_project() {
    let dir = scratch("gswiz-wizard");
    let mut ui = Harness {
        ctx: egui::Context::default(),
        time: 0.0,
        texts: Vec::new(),
        state: ProjectBrowserState {
            parent: dir.display().to_string(),
            ..Default::default()
        },
    };
    // Spec 143 § 3.2 defaults.
    assert_eq!(ui.state.template, "first_person");
    assert_eq!(ui.state.name, "My Game");
    assert!(ui.state.starter);
    assert_eq!(ui.state.platforms, [regia_templates::creation::host_platform()]);
    assert_eq!(ui.state.seat, regia_templates::AgentSeat::Assist);
    // Arrow keys move the gallery highlight; Enter picks.
    ui.click("New project");
    ui.key(egui::Key::ArrowRight);
    assert_eq!(ui.state.template, "third_person");
    ui.key(egui::Key::ArrowLeft);
    ui.key(egui::Key::ArrowLeft);
    assert_eq!(ui.state.template, "blank");
    ui.key(egui::Key::ArrowRight);
    ui.key(egui::Key::Enter);
    assert_eq!(ui.state.page, WizardPage::Options);
    assert_eq!(ui.state.template, "first_person");
    // Options: Visual is offered by no template and stays off; starter content off, Drive seat.
    ui.click("Visual (logic graphs)");
    assert_eq!(ui.state.gameplay, regia_templates::Gameplay::Rust);
    ui.click("Starter content");
    assert!(!ui.state.starter);
    ui.click("Drive");
    assert_eq!(ui.state.seat, regia_templates::AgentSeat::Drive);
    for line in ["Learn more", "not checked"] {
        assert!(ui.texts.iter().any(|(t, _)| t == line), "{line}");
    }
    ui.click("Next");
    assert_eq!(ui.state.page, WizardPage::Place);
    ui.state.name = "Wizard Game".into();
    assert_eq!(ui.click("Create project"), Some(BrowserAction::Create));
    let mut world = World::new();
    let mut wrote = Vec::new();
    let mut total = 0;
    let (created, opened) =
        project::create_and_open_with_progress(&mut world, &ui.state.choices(), &mut |step| {
            assert_eq!(step.done, wrote.len() + 1);
            assert!(dir.join("wizard_game").join(step.relative_path).is_file());
            total = step.total;
            wrote.push(step.relative_path.to_string());
        })
        .expect("create");
    assert!(wrote.iter().any(|path| path == "Regia.toml"), "{wrote:?}");
    assert_eq!(wrote.last().map(String::as_str), Some("Cargo.lock"));
    assert_eq!(total, wrote.len());
    assert_eq!(
        wrote.len(),
        wrote.iter().collect::<std::collections::BTreeSet<_>>().len()
    );
    assert_eq!(created.seat, regia_templates::AgentSeat::Drive);
    let toml = manifest(&opened.root);
    assert_eq!(toml["agent"]["seat"].as_str(), Some("drive"));
    assert!(toml.get("starter").is_none(), "starter off: {toml}");
    let host = regia_templates::creation::host_platform();
    assert_eq!(toml["platforms"][host]["enabled"].as_bool(), Some(true));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_gallery_filters_by_dimension_and_more() {
    let dir = scratch("gswiz-gallery");
    let mut ui = Harness {
        ctx: egui::Context::default(),
        time: 0.0,
        texts: Vec::new(),
        state: ProjectBrowserState::default(),
    };
    ui.click("New project");
    let drawn = |ui: &Harness, label: &str| ui.texts.iter().any(|(t, _)| t == label);
    assert!(drawn(&ui, "First Person") && !drawn(&ui, "Top Down"));
    ui.click("More");
    ui.frame(vec![]);
    assert!(drawn(&ui, "Top Down") && drawn(&ui, "Net Game") && !drawn(&ui, "Quick"));
    ui.click("2D");
    ui.frame(vec![]);
    // Spec 143 § 3.2: with no 2D gallery template the default stays unset and the 3D id is kept.
    assert_eq!(ui.state.template, "first_person");
    assert_eq!(
        project::gallery_default_id(regia_templates::Dimension::ThreeD),
        Some("first_person")
    );
    assert_eq!(
        project::gallery_default_id(regia_templates::Dimension::TwoD),
        None
    );
    assert!(!drawn(&ui, "First Person"), "no 2D template ships yet");
    assert!(
        ui.texts
            .iter()
            .any(|(t, _)| t.starts_with("No templates of this kind yet")),
        "the empty 2D gallery says so"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_empty_gallery_cannot_advance_to_create_a_hidden_template() {
    let dir = scratch("gswiz-empty-gallery");
    let mut ui = Harness {
        ctx: egui::Context::default(),
        time: 0.0,
        texts: Vec::new(),
        state: ProjectBrowserState::default(),
    };
    ui.click("New project");
    ui.click("2D");
    ui.click("Next");
    assert_eq!(ui.state.page, WizardPage::Gallery);
    ui.key(egui::Key::Enter);
    assert_eq!(ui.state.page, WizardPage::Gallery);
    ui.click("3D");
    ui.click("Next");
    assert_eq!(ui.state.page, WizardPage::Options);
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn hiding_more_templates_restores_a_visible_gallery_selection() {
    let dir = scratch("gswiz-hidden-template");
    let mut ui = Harness {
        ctx: egui::Context::default(),
        time: 0.0,
        texts: Vec::new(),
        state: ProjectBrowserState::default(),
    };
    ui.click("New project");
    ui.click("More");
    ui.click("Top Down");
    assert_eq!(ui.state.template, "top_down");
    ui.click("More");
    assert_eq!(ui.state.template, "first_person");
    ui.click("Next");
    ui.frame(vec![]);
    assert!(ui.state.starter, "options follow the visible template");
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn creation_keeps_the_project_when_opening_fails() {
    let dir = scratch("gswiz-open-warning");
    let root = dir.join("warning_game");
    let mut world = World::new();
    let choices = project::NewProjectChoices {
        name: "Warning Game".into(),
        parent: dir.clone(),
        template: "blank".into(),
        options: Default::default(),
    };
    let result = project::create_and_open_with_progress(&mut world, &choices, &mut |step| {
        if step.done == step.total {
            std::fs::rename(root.join("Regia.toml"), root.join("saved.toml")).expect("inject open refusal");
        }
    });
    std::fs::rename(root.join("saved.toml"), root.join("Regia.toml")).expect("restore manifest");
    let kept = root.join("game/src/lib.rs").is_file();
    std::fs::remove_dir_all(&dir).expect("cleanup");
    let (created, opened) = result.expect("creation succeeds even when opening is refused");
    assert_eq!(created.root, root);
    assert_eq!(opened.root, root);
    assert!(
        opened
            .warning
            .as_deref()
            .is_some_and(|warning| warning.contains("Regia.toml"))
    );
    assert!(kept, "the successfully generated project is retained");
}

#[test]
fn creation_write_failure_restores_the_target_through_the_public_api() {
    for empty_target in [false, true] {
        let dir = scratch("gswiz-api-rollback");
        let root = dir.join("api_lock_game");
        if empty_target {
            std::fs::create_dir_all(&root).expect("empty target");
        }
        let choices = project::NewProjectChoices {
            name: "API Lock Game".into(),
            parent: dir.clone(),
            template: "blank".into(),
            options: Default::default(),
        };
        let result = project::create_project_with_progress(&choices, &mut |step| {
            if step.done == 1 {
                std::fs::create_dir(root.join("Cargo.lock")).expect("inject lock write failure");
            }
        });
        let restored = if empty_target {
            root.is_dir() && std::fs::read_dir(&root).expect("target").next().is_none()
        } else {
            !root.exists()
        };
        std::fs::remove_dir_all(dir).expect("cleanup");
        assert_eq!(result.expect_err("write refusal").code, "location_not_writable");
        assert!(
            restored,
            "the public creator must restore the target on a write failure"
        );
    }
}
