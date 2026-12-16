// SPDX-License-Identifier: MPL-2.0
//! Project Settings → Packaging → Content encryption UI and documentation tests (BLD-06,
//! ADR-14154): verifies the section is wired under Packaging, exposes localized profile checkboxes
//! and key actions with accessible names, keeps keys outside the repository, uses the global undo
//! stack, caches per-frame key lookups, virtualizes large profile lists, and matches the book.

use std::path::{Path, PathBuf};

use egui::accesskit::{Action, ActionRequest, Role, TreeId};
use regia_ecs::prelude::*;
use regia_editor::a11y_audit;
use regia_editor::a11y_bridge;
use regia_editor::command::{UndoStack, redo_world, undo_world};
use regia_editor::content_encryption::{ContentEncryptionUiState, ContentKeyLookup, settings_section};
use regia_editor::project_settings::ProjectSettingsState;
use regia_editor::theme::{self, ThemeTokens};

const MANIFEST: &str = "[project]\nname = \"Sealed\"\nid = \"com.example.sealed\"\n\n\
    [profiles.demo]\nentry_levels = [\"levels/main.level.ron\"]\n\n\
    [profiles.srv]\nentry_levels = [\"levels/main.level.ron\"]\ntarget = \"server\"\n";

/// Serializes the UI tests of this binary. `closure_settings::manifest_revision()` is a process-wide
/// counter that every `Regia.toml` write bumps, and it is part of the key-status cache key, so a test
/// writing a manifest on another thread would invalidate the cache under a test that counts lookups.
static UI_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Takes `UI_TEST_LOCK`; a panic in another test does not poison the lock for the rest.
fn serial() -> std::sync::MutexGuard<'static, ()> {
    UI_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn fixture(tag: &str, manifest: &str) -> (World, ProjectSettingsState, PathBuf, PathBuf) {
    let base = regia_test_utils::unique_temp_dir(tag);
    let root = base.join("project");
    let config = base.join("config");
    std::fs::create_dir_all(&root).expect("project dir");
    std::fs::write(root.join("Regia.toml"), manifest).expect("manifest");
    let mut world = World::new();
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(root.clone()),
    });
    world.insert_resource(UndoStack::new());
    world.insert_resource(ContentKeyLookup {
        config_dir: Some(config.clone()),
        ignore_env: true,
    });
    let mut settings = ProjectSettingsState::default();
    settings.load(&root).expect("load project settings");
    (world, settings, root, config)
}

fn draw_packaging_frame(
    ctx: &egui::Context,
    world: &mut World,
    settings: &mut ProjectSettingsState,
    root: &Path,
    events: Vec<egui::Event>,
) -> egui::accesskit::TreeUpdate {
    let raw = egui::RawInput {
        events,
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1200.0, 900.0),
        )),
        focused: true,
        ..Default::default()
    };
    let mut output = ctx.run_ui(raw, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                regia_editor::creators::project_settings_pages(ui, world, settings, root);
            });
        });
    });
    output.textures_delta.clear();
    output
        .platform_output
        .accesskit_update
        .expect("AccessKit tree update")
}

fn draw_section_frame(
    ctx: &egui::Context,
    world: &mut World,
    settings: &mut ProjectSettingsState,
    root: &Path,
    events: Vec<egui::Event>,
) -> egui::accesskit::TreeUpdate {
    let raw = egui::RawInput {
        events,
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(900.0, 640.0),
        )),
        focused: true,
        ..Default::default()
    };
    let mut output = ctx.run_ui(raw, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            settings_section(ui, world, settings, root);
        });
    });
    output.textures_delta.clear();
    output
        .platform_output
        .accesskit_update
        .expect("AccessKit tree update")
}

fn find_node<'a>(
    update: &'a egui::accesskit::TreeUpdate,
    role: Role,
    needle: &str,
) -> (egui::accesskit::NodeId, &'a egui::accesskit::Node) {
    update
        .nodes
        .iter()
        .find(|(_, node)| node.role() == role && node.label().is_some_and(|label| label.contains(needle)))
        .map(|(id, node)| (*id, node))
        .unwrap_or_else(|| {
            let names = a11y_audit::widget_names(update);
            panic!("missing {role:?} containing {needle:?}; widgets: {names:?}");
        })
}

fn click_in_packaging(
    ctx: &egui::Context,
    world: &mut World,
    settings: &mut ProjectSettingsState,
    root: &Path,
    update: &egui::accesskit::TreeUpdate,
    role: Role,
    needle: &str,
) -> egui::accesskit::TreeUpdate {
    let (target, _) = find_node(update, role, needle);
    let request = egui::Event::AccessKitActionRequest(ActionRequest {
        action: Action::Click,
        target_tree: TreeId::ROOT,
        target_node: target,
        data: None,
    });
    let _ = draw_packaging_frame(ctx, world, settings, root, vec![request]);
    draw_packaging_frame(ctx, world, settings, root, vec![])
}

fn click_in_section(
    ctx: &egui::Context,
    world: &mut World,
    settings: &mut ProjectSettingsState,
    root: &Path,
    update: &egui::accesskit::TreeUpdate,
    role: Role,
    needle: &str,
) -> egui::accesskit::TreeUpdate {
    let (target, _) = find_node(update, role, needle);
    let request = egui::Event::AccessKitActionRequest(ActionRequest {
        action: Action::Click,
        target_tree: TreeId::ROOT,
        target_node: target,
        data: None,
    });
    let _ = draw_section_frame(ctx, world, settings, root, vec![request]);
    draw_section_frame(ctx, world, settings, root, vec![])
}

fn key_event(key: egui::Key) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }
}

fn encrypt_flag(root: &Path, profile: &str) -> Option<bool> {
    let table: toml::Table = std::fs::read_to_string(root.join("Regia.toml"))
        .expect("read manifest")
        .parse()
        .expect("parse manifest");
    table
        .get("profiles")?
        .get(profile)?
        .get("encrypt_content")?
        .as_bool()
}

fn walk_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push(path);
            }
        }
    }
    out
}

#[test]
fn project_settings_packaging_exposes_content_encryption_controls() {
    let _serial = serial();
    let (mut world, mut settings, root, _config) = fixture("ce_ui_wired", MANIFEST);
    let ctx = egui::Context::default();
    ctx.enable_accesskit();

    let update = draw_packaging_frame(&ctx, &mut world, &mut settings, &root, vec![]);
    let update = click_in_packaging(
        &ctx,
        &mut world,
        &mut settings,
        &root,
        &update,
        Role::Button,
        "Packaging",
    );

    let names = a11y_audit::widget_names(&update);
    assert!(
        names
            .iter()
            .any(|(role, label)| role == "CheckBox" && label.contains("demo")),
        "Packaging must expose a profile encryption checkbox for `demo`: {names:?}"
    );
    assert!(
        names
            .iter()
            .any(|(role, label)| role == "Button" && label.contains("Generate key")),
        "Packaging must expose a Generate key button: {names:?}"
    );
    assert!(
        names
            .iter()
            .any(|(role, label)| role == "Button" && label.contains("Refresh key status")),
        "Packaging must expose a Refresh key status button: {names:?}"
    );
    let labels = a11y_audit::label_names(&update);
    assert!(
        labels.iter().any(|text| text.contains("not copy protection")),
        "Packaging must show the embedded-key limitation notice: {labels:?}"
    );
}

#[test]
fn project_settings_content_encryption_toggles_profile_with_single_undo() {
    let _serial = serial();
    let (mut world, mut settings, root, _config) = fixture("ce_ui_undo", MANIFEST);
    let before = std::fs::read_to_string(root.join("Regia.toml")).expect("before manifest");
    let ctx = egui::Context::default();
    ctx.enable_accesskit();

    let update = draw_section_frame(&ctx, &mut world, &mut settings, &root, vec![]);
    // Server profile checkbox starts disabled so it cannot be turned on.
    let (_, srv_node) = find_node(&update, Role::CheckBox, "srv");
    assert!(srv_node.is_disabled(), "server profile checkbox must be disabled");

    // Toggle client profile `demo` on through the UI checkbox.
    let _update = click_in_section(
        &ctx,
        &mut world,
        &mut settings,
        &root,
        &update,
        Role::CheckBox,
        "demo",
    );
    assert_eq!(encrypt_flag(&root, "demo"), Some(true));
    assert_eq!(encrypt_flag(&root, "srv"), None);
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);

    // Undo restores the exact original bytes and clears the checkbox on the next draw.
    assert!(undo_world(&mut world));
    assert_eq!(
        std::fs::read_to_string(root.join("Regia.toml")).expect("undone manifest"),
        before
    );
    let after_undo = draw_section_frame(&ctx, &mut world, &mut settings, &root, vec![]);
    let (_, demo_after_undo) = find_node(&after_undo, Role::CheckBox, "demo");
    assert_eq!(
        demo_after_undo.toggled(),
        Some(egui::accesskit::Toggled::False),
        "checkbox must reflect undone manifest immediately"
    );

    // Redo restores encrypt_content = true.
    assert!(redo_world(&mut world));
    assert_eq!(encrypt_flag(&root, "demo"), Some(true));
    let after_redo = draw_section_frame(&ctx, &mut world, &mut settings, &root, vec![]);
    let (_, demo_after_redo) = find_node(&after_redo, Role::CheckBox, "demo");
    assert_eq!(
        demo_after_redo.toggled(),
        Some(egui::accesskit::Toggled::True),
        "checkbox must reflect redone manifest immediately"
    );

    // Unrelated unsaved edits in ProjectSettingsState survive a toggle.
    settings.set_project_string("name", "Unsaved Title");
    assert!(settings.is_dirty());
    let _ = click_in_section(
        &ctx,
        &mut world,
        &mut settings,
        &root,
        &after_redo,
        Role::CheckBox,
        "demo",
    );
    assert_eq!(encrypt_flag(&root, "demo"), None);
    assert!(
        settings.is_dirty(),
        "unrelated unsaved Project Settings edits must stay dirty"
    );
    assert_eq!(settings.project_string("name"), "Unsaved Title");
}

#[test]
fn project_settings_content_encryption_generates_key_outside_repo_and_never_leaks_secret() {
    let _serial = serial();
    let (mut world, mut settings, root, config) = fixture("ce_ui_genkey", MANIFEST);
    let ctx = egui::Context::default();
    ctx.enable_accesskit();

    let update = draw_section_frame(&ctx, &mut world, &mut settings, &root, vec![]);
    let (_, gen_before) = find_node(&update, Role::Button, "Generate key");
    assert!(
        !gen_before.is_disabled(),
        "Generate key must be enabled when no per-user key exists"
    );

    let after_gen = click_in_section(
        &ctx,
        &mut world,
        &mut settings,
        &root,
        &update,
        Role::Button,
        "Generate key",
    );

    // Generating a per-user key is not a document edit (stays off the global undo stack).
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);

    let key_path = config.join("content-keys").join("com.example.sealed.key");
    assert!(
        key_path.exists(),
        "per-user key file must be created outside the project"
    );
    let key_hex = std::fs::read_to_string(&key_path)
        .expect("read key file")
        .lines()
        .find(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
        .expect("key line")
        .trim()
        .to_owned();
    assert_eq!(key_hex.len(), 64);

    // Nothing under the project directory contains the key.
    for file in walk_files(&root) {
        let bytes = std::fs::read(&file).expect("read project file");
        assert!(
            !String::from_utf8_lossy(&bytes).contains(&key_hex),
            "project file {} must never contain the key",
            file.display()
        );
    }

    // UI shows key source and key id, disables Generate key (never overwrites), and never leaks the secret key.
    let (_, gen_after) = find_node(&after_gen, Role::Button, "Generate key");
    assert!(
        gen_after.is_disabled(),
        "Generate key must be disabled once the per-user key file exists"
    );
    let labels = a11y_audit::label_names(&after_gen);
    assert!(
        labels
            .iter()
            .any(|text| text.contains("Key ready") && text.contains("Per-user key file")),
        "UI must display key ready and source: {labels:?}"
    );
    for text in &labels {
        assert!(
            !text.contains(&key_hex),
            "UI label must never leak the raw key hex: {text}"
        );
    }
    if let Some(status) = world.resource::<ContentEncryptionUiState>().status_message() {
        assert!(
            !status.contains(&key_hex),
            "status message must never leak the key"
        );
    }
}

#[test]
fn project_settings_content_encryption_keyboard_a11y_and_ui_scale() {
    let _serial = serial();
    let (mut world, mut settings, root, _config) = fixture("ce_ui_a11y_kbd", MANIFEST);
    let ctx = egui::Context::default();
    ctx.enable_accesskit();

    for tokens in [ThemeTokens::regia_default(), ThemeTokens::paper()] {
        theme::apply(&ctx, &tokens);
        for scale in [1.0_f32, 1.5_f32] {
            ctx.set_zoom_factor(scale);
            let update = draw_section_frame(&ctx, &mut world, &mut settings, &root, vec![]);
            let unnamed = a11y_audit::unnamed_widgets(&update);
            assert!(
                unnamed.is_empty(),
                "scale {scale}: every interactive widget must have an accessible name: {unnamed:?}"
            );
            for (role, label) in a11y_audit::widget_names(&update) {
                assert!(
                    a11y_bridge::spoken(&label),
                    "scale {scale}: interactive {role} must have a spoken name, got {label:?}"
                );
            }
        }
    }
    ctx.set_zoom_factor(1.0);
    theme::apply(&ctx, &ThemeTokens::regia_default());

    // Tab through the section until keyboard focus lands on the `demo` checkbox, then toggle with Space.
    let update = draw_section_frame(&ctx, &mut world, &mut settings, &root, vec![]);
    let (demo_node_id, _) = find_node(&update, Role::CheckBox, "demo");
    let mut focused_demo = false;
    for _ in 0..16 {
        let next = draw_section_frame(
            &ctx,
            &mut world,
            &mut settings,
            &root,
            vec![key_event(egui::Key::Tab)],
        );
        if next.focus == demo_node_id {
            focused_demo = true;
            break;
        }
    }
    assert!(
        focused_demo,
        "keyboard Tab navigation must reach the `demo` encryption checkbox"
    );

    let _ = draw_section_frame(
        &ctx,
        &mut world,
        &mut settings,
        &root,
        vec![key_event(egui::Key::Space)],
    );
    let _ = draw_section_frame(&ctx, &mut world, &mut settings, &root, vec![]);
    assert_eq!(
        encrypt_flag(&root, "demo"),
        Some(true),
        "Space on the focused checkbox must toggle encrypt_content in Regia.toml"
    );
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);
}

#[test]
fn project_settings_content_encryption_caches_key_lookup_and_virtualizes_many_profiles() {
    let _serial = serial();
    let mut manifest = String::from("[project]\nname = \"Many\"\nid = \"com.example.many\"\n\n");
    for i in 0..200 {
        manifest.push_str(&format!(
            "[profiles.p{i:03}]\nentry_levels = [\"levels/main.level.ron\"]\n\n"
        ));
    }
    let (mut world, mut settings, root, _config) = fixture("ce_ui_perf", &manifest);
    let ctx = egui::Context::default();
    ctx.enable_accesskit();

    let mut update = draw_section_frame(&ctx, &mut world, &mut settings, &root, vec![]);
    for _ in 0..19 {
        update = draw_section_frame(&ctx, &mut world, &mut settings, &root, vec![]);
    }
    let ui_state = world.resource::<ContentEncryptionUiState>();
    assert_eq!(
        ui_state.key_refresh_count(),
        1,
        "20 steady frames must perform only one cached key lookup"
    );
    assert!(
        ui_state.drawn_profile_rows() > 0 && ui_state.drawn_profile_rows() < 200,
        "200 profiles must be virtualized to visible rows, drew {}",
        ui_state.drawn_profile_rows()
    );

    // Explicit Refresh re-checks key status once.
    let _ = click_in_section(
        &ctx,
        &mut world,
        &mut settings,
        &root,
        &update,
        Role::Button,
        "Refresh key status",
    );
    assert_eq!(
        world.resource::<ContentEncryptionUiState>().key_refresh_count(),
        2,
        "clicking Refresh key status must refresh the cached key status once"
    );
}

#[test]
fn book_and_user_guide_document_opt_in_content_encryption_and_embedded_key_limit() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf();
    let packaging = std::fs::read_to_string(repo_root.join("book/user-guide/packaging.md"))
        .expect("read book/user-guide/packaging.md");
    assert!(
        !packaging.contains("they do not hide or encrypt anything"),
        "book/user-guide/packaging.md still claims profiles never encrypt anything"
    );
    assert!(
        packaging.contains("encrypt_content"),
        "book/user-guide/packaging.md must document opt-in encrypt_content"
    );
    assert!(
        packaging.contains("not copy protection"),
        "book/user-guide/packaging.md must state plainly that an embedded key is not copy protection"
    );
    assert!(
        packaging.contains("Project Settings"),
        "book/user-guide/packaging.md must mention the Project Settings UI"
    );

    let agents = std::fs::read_to_string(repo_root.join("book/agents/content-encryption.md"))
        .expect("read book/agents/content-encryption.md");
    assert!(
        !agents.contains("a Project Settings UI control is planned"),
        "book/agents/content-encryption.md still claims the Project Settings UI control is planned"
    );
    assert!(
        agents.contains("## Project Settings UI"),
        "book/agents/content-encryption.md must document the Project Settings UI section"
    );
}

fn draw_section_frame_with_discard(
    ctx: &egui::Context,
    world: &mut World,
    settings: &mut ProjectSettingsState,
    root: &Path,
    events: Vec<egui::Event>,
    discard_first_pass: bool,
) -> (usize, Vec<(String, egui::Pos2)>) {
    let raw = egui::RawInput {
        events,
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(900.0, 640.0),
        )),
        focused: true,
        ..Default::default()
    };
    let mut passes = 0usize;
    let mut output = ctx.run_ui(raw, |ui| {
        passes += 1;
        if discard_first_pass && ui.ctx().current_pass_index() == 0 {
            ui.ctx()
                .request_discard("test: rerun section in a second pass of this frame");
        }
        egui::CentralPanel::default().show(ui, |ui| {
            settings_section(ui, world, settings, root);
        });
    });
    output.textures_delta.clear();
    fn walk_text(shape: &egui::Shape, out: &mut Vec<(String, egui::Pos2)>) {
        match shape {
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk_text(s, out)),
            egui::Shape::Text(text) => out.push((
                text.galley.text().to_owned(),
                shape.visual_bounding_rect().center(),
            )),
            _ => {}
        }
    }
    let mut texts = Vec::new();
    for clipped in &output.shapes {
        walk_text(&clipped.shape, &mut texts);
    }
    (passes, texts)
}

fn pointer_click_section(
    ctx: &egui::Context,
    world: &mut World,
    settings: &mut ProjectSettingsState,
    root: &Path,
    label_needle: &str,
    discard_first_pass: bool,
) -> usize {
    let (_, texts) = draw_section_frame_with_discard(ctx, world, settings, root, vec![], false);
    let pos = texts
        .iter()
        .find(|(text, _)| text.contains(label_needle))
        .map(|(_, pos)| *pos)
        .unwrap_or_else(|| panic!("missing widget text containing {label_needle:?}: {texts:?}"));
    let button = |pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    let _ = draw_section_frame_with_discard(
        ctx,
        world,
        settings,
        root,
        vec![egui::Event::PointerMoved(pos)],
        false,
    );
    let _ = draw_section_frame_with_discard(ctx, world, settings, root, vec![button(true)], false);
    let (passes, _) = draw_section_frame_with_discard(
        ctx,
        world,
        settings,
        root,
        vec![button(false)],
        discard_first_pass,
    );
    let _ = draw_section_frame_with_discard(ctx, world, settings, root, vec![], false);
    passes
}

#[test]
fn project_settings_content_encryption_two_pass_frame_acts_once() {
    let _serial = serial();
    let (mut world, mut settings, root, _config) = fixture("ce_ui_two_pass", MANIFEST);
    let ctx = egui::Context::default();

    // Pointer click on a profile checkbox in a two-pass egui frame must toggle once and push one undo entry.
    let passes = pointer_click_section(
        &ctx,
        &mut world,
        &mut settings,
        &root,
        "Encrypt paks for profile demo",
        true,
    );
    assert!(passes >= 2, "test must exercise a two-pass egui frame");
    assert_eq!(
        encrypt_flag(&root, "demo"),
        Some(true),
        "second pass of the click frame must not revert the profile toggle"
    );
    assert_eq!(
        world.resource::<UndoStack>().undo_depth(),
        1,
        "one checkbox click in a two-pass frame must push exactly one undo entry"
    );

    // Pointer click on Refresh key status in a two-pass frame must trigger exactly one key lookup.
    let _ = draw_section_frame_with_discard(&ctx, &mut world, &mut settings, &root, vec![], false);
    let refreshes_before = world.resource::<ContentEncryptionUiState>().key_refresh_count();
    let passes = pointer_click_section(&ctx, &mut world, &mut settings, &root, "Refresh key status", true);
    assert!(passes >= 2, "test must exercise a two-pass egui frame");
    let _ = draw_section_frame_with_discard(&ctx, &mut world, &mut settings, &root, vec![], false);
    assert_eq!(
        world.resource::<ContentEncryptionUiState>().key_refresh_count(),
        refreshes_before + 1,
        "one Refresh click in a two-pass frame must refresh key status once"
    );
}
