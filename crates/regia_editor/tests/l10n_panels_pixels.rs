// SPDX-License-Identifier: MPL-2.0
//! Keying changes no pixel (`docs/specs/126-editor-localization.md` § 15.3): five panels of the
//! 8046 half (`inspector`, `content`, `anim_graph`, `material_graph`, `localization`) and five of
//! the 8047 half (`outliner`, `preferences`, `project_settings`, `ui_designer`, `viewport` with
//! its toolbar), drawn headless at 1280x800 in `en`, and the menu bar's drawn items.
//!
//! The base-versus-head check compares PNG bytes with no tolerance:
//! `REGIA_L10N_PIXELS_RECORD=<dir>` writes `<panel>.png` on the base, and
//! `REGIA_L10N_PIXELS_COMPARE=<dir>` on the head fails on any byte that differs (a difference is a
//! keying bug, never a re-capture). Without either variable the test draws every panel twice and
//! checks the render is deterministic and not blank, so the comparison is meaningful.

use std::path::PathBuf;

use regia_app::prelude::*;
use regia_editor::anim::capture::{AnimPanel, render_ui_offscreen};
use regia_editor::content::ContentBrowserState;
use regia_editor::level_io;
use regia_editor::shell::EditorShell;
use regia_editor::ui_capture::png_bytes;
use regia_render::RenderDevice;

const SIZE: [u32; 2] = [1280, 800];

fn edit_app() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    let open = level_io::new_level(app.world_mut());
    app.world_mut().insert_resource(open);
    regia_editor::agent_ext::install(app.world_mut());
    regia_editor::headless::install(app.world_mut());
    app.finish_plugins();
    app.update();
    app
}

/// Draws `panel` into a PNG.
fn capture(device: &RenderDevice, panel: &str) -> Vec<u8> {
    let mut app = edit_app();
    let world = app.world_mut();
    let image = render_ui_offscreen(device, SIZE, 3, |ui| match panel {
        "inspector" => regia_editor::inspector::inspector_panel(ui, world),
        "content" => {
            let mut state = ContentBrowserState::default();
            let mut open = world.resource::<level_io::OpenLevel>().clone();
            regia_editor::content::content_browser_panel(ui, world, &mut state, &mut open);
        }
        "anim_graph" => AnimPanel::Graph.draw(ui, world, Some(device)),
        "material_graph" => {
            regia_editor::matgraph_editor::panel::matgraph_editor_panel(ui, world, Some(device))
        }
        "localization" => regia_editor::loc_panel::loc_panel(ui, world, None),
        "outliner" => regia_editor::outliner::outliner_panel(ui, world),
        "preferences" => regia_editor::prefs_panel::preferences_panel(ui, world),
        "project_settings" => {
            let mut state = regia_editor::project_settings::ProjectSettingsState::default();
            regia_editor::project_settings::project_settings_panel(
                ui,
                &mut state,
                Some(std::path::Path::new("l10n-pixels-project")),
            );
        }
        "ui_designer" => regia_editor::ui_designer_panel::ui_designer_panel(ui, world),
        "viewport" => {
            let mut state = regia_editor::viewport::ViewportPanelState::default();
            regia_editor::viewport::viewport_panel(ui, world, Some(device), &mut state);
        }
        other => panic!("unknown panel {other}"),
    })
    .expect("the panel renders offscreen");
    png_bytes(&image).expect("encode the capture")
}

/// Draws every panel of `panels` twice (deterministic, not blank) and records or compares the PNG.
fn check_panels(panels: &[&str]) {
    // One device per process: the two panel tests run on parallel threads (check-gpu-devices).
    let device = RenderDevice::shared_headless()
        .unwrap_or_else(|err| panic!("no GPU adapter (lavapipe or WARP): {err}"));
    let record = std::env::var_os("REGIA_L10N_PIXELS_RECORD").map(PathBuf::from);
    let compare = std::env::var_os("REGIA_L10N_PIXELS_COMPARE").map(PathBuf::from);
    let mut differing = Vec::new();
    for panel in panels {
        let first = capture(&device, panel);
        let second = capture(&device, panel);
        assert!(
            first == second,
            "{panel}: two draws of the same state differ (not deterministic)"
        );
        assert!(
            first.len() > 2000,
            "{panel}: the capture looks blank ({} bytes)",
            first.len()
        );
        if let Some(dir) = &record {
            std::fs::create_dir_all(dir).expect("create the record dir");
            std::fs::write(dir.join(format!("{panel}.png")), &first).expect("record the capture");
        }
        if let Some(dir) = &compare {
            let base = std::fs::read(dir.join(format!("{panel}.png"))).unwrap_or_else(|err| {
                panic!("{panel}: no recorded base capture in {}: {err}", dir.display())
            });
            if base != first {
                differing.push(*panel);
            }
        }
    }
    assert!(
        differing.is_empty(),
        "keying changed the pixels of: {differing:?}"
    );
}

#[test]
fn panels_a_m_are_pixel_identical_after_keying() {
    check_panels(&[
        "inspector",
        "content",
        "anim_graph",
        "material_graph",
        "localization",
    ]);
}

#[test]
fn panels_n_z_are_pixel_identical_after_keying() {
    check_panels(&[
        "outliner",
        "preferences",
        "project_settings",
        "ui_designer",
        "viewport",
    ]);
}

/// The menu bar's drawn items (`menu path`, action id, drawn text) with every menu open, as
/// `agent_parity::record_menus` sees them.
fn drawn_menus() -> String {
    let dir = regia_test_utils::unique_temp_dir("l10n_pixels_menus");
    std::fs::create_dir_all(dir.join("assets")).expect("assets");
    std::fs::write(dir.join("Regia.toml"), "[project]\nname = \"M\"\n").expect("manifest");
    let mut app = App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    let open = level_io::new_level(app.world_mut());
    app.world_mut().insert_resource(open);
    app.world_mut()
        .insert_resource(regia_editor::viewport_ops::RecentLevels {
            paths: vec![PathBuf::from("assets/maps/a.level.ron")],
        });
    let mut shell = EditorShell::new(None, Some(dir.clone()));
    let ctx = egui::Context::default();
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1600.0, 1000.0),
        )),
        ..Default::default()
    };
    let mut drawn = Vec::new();
    let mut output = ctx.run_ui(raw, |ui| {
        let ((), items) = regia_editor::agent_parity::record_menus(|| shell.ui(ui, app.world_mut(), None));
        drawn = items;
    });
    output.textures_delta.clear();
    std::fs::remove_dir_all(&dir).ok();
    drawn
        .iter()
        .map(|item| format!("{}\t{}\t{}\n", item.menu, item.action, item.text))
        .collect()
}

#[test]
fn the_menu_bar_draws_the_same_labels_after_keying() {
    let text = drawn_menus();
    assert!(
        text.lines().count() > 40,
        "the menu bar drew only {} items",
        text.lines().count()
    );
    assert_eq!(text, drawn_menus(), "two draws of the menu bar differ");
    if let Some(dir) = std::env::var_os("REGIA_L10N_PIXELS_RECORD").map(PathBuf::from) {
        std::fs::create_dir_all(&dir).expect("create the record dir");
        std::fs::write(dir.join("menus.txt"), &text).expect("record the menus");
    }
    if let Some(dir) = std::env::var_os("REGIA_L10N_PIXELS_COMPARE").map(PathBuf::from) {
        let base = std::fs::read_to_string(dir.join("menus.txt"))
            .unwrap_or_else(|err| panic!("no recorded menus in {}: {err}", dir.display()));
        assert_eq!(base, text, "keying changed the menu bar's drawn labels");
    }
}
