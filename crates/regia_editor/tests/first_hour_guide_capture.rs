// SPDX-License-Identifier: MPL-2.0
//! Offscreen UI capture of the guided first-hour walk-through driven through `editor.first_hour`
//! (ADR-13689, `book/agents/first-hour-guide.md`). Renders the full editor shell with
//! `egui-wgpu` (`regia_editor::ui_capture`), checks that the highlight outline pixels appear
//! around the highlighted control and that the step panel changes pixels against an inactive
//! control frame, and writes PNGs when `REGIA_FIRST_HOUR_SHOTS` is set.

use std::path::Path;

use regia_app::prelude::*;
use regia_editor::command::UndoStack;
use regia_editor::first_hour_guide::FirstHourGuide;
use regia_editor::shell::EditorShell;
use regia_editor::ui_capture::{png_bytes, render_ui_offscreen};
use serde_json::{Value, json};

static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn edit_app(project: &Path) -> (App, EditorShell) {
    std::fs::create_dir_all(project.join("assets/levels")).expect("levels dir");
    std::fs::write(project.join("Regia.toml"), "[project]\nname = \"GuideShot\"\n").expect("manifest");
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.init_resource::<UndoStack>()
        .init_resource::<regia_editor::selection::Selection>()
        .init_resource::<regia_editor::viewport::EditorCamera>()
        .init_resource::<regia_editor::viewport::GizmoState>()
        .init_resource::<regia_editor::viewport::ViewportSettings>();
    let open = regia_editor::level_io::new_level(app.world_mut());
    app.world_mut().insert_resource(open);
    app.world_mut()
        .insert_resource(regia_editor::agent_ext::EditorProject {
            root: Some(project.to_path_buf()),
        });
    regia_editor::agent_ext::install(app.world_mut());
    app.update();
    let shell = EditorShell::new(None, Some(project.to_path_buf()));
    (app, shell)
}

fn call(world: &mut World, method: &str, params: Value) -> Value {
    let (_, handler) = regia_editor::agent_ext::all_methods()
        .into_iter()
        .find(|(schema, _)| schema.name == method)
        .unwrap_or_else(|| panic!("{method} is installed"));
    handler(world, &params).unwrap_or_else(|err| panic!("{method}: {err:?}"))
}

fn count_color_near_rect(
    image: &egui::ColorImage,
    rect: egui::Rect,
    color: egui::Color32,
    pad: f32,
) -> usize {
    let x0 = ((rect.min.x - pad).floor().max(0.0) as usize).min(image.size[0]);
    let y0 = ((rect.min.y - pad).floor().max(0.0) as usize).min(image.size[1]);
    let x1 = ((rect.max.x + pad).ceil().max(0.0) as usize).min(image.size[0]);
    let y1 = ((rect.max.y + pad).ceil().max(0.0) as usize).min(image.size[1]);
    let mut hits = 0;
    for y in y0..y1 {
        for x in x0..x1 {
            let p = image.pixels[y * image.size[0] + x];
            let dr = (i32::from(p.r()) - i32::from(color.r())).abs();
            let dg = (i32::from(p.g()) - i32::from(color.g())).abs();
            let db = (i32::from(p.b()) - i32::from(color.b())).abs();
            if dr <= 12 && dg <= 12 && db <= 12 {
                hits += 1;
            }
        }
    }
    hits
}

fn diff_pixels(a: &egui::ColorImage, b: &egui::ColorImage) -> usize {
    a.pixels.iter().zip(&b.pixels).filter(|(pa, pb)| pa != pb).count()
}

#[test]
fn first_hour_guide_panel_and_highlight_capture_via_agent() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = match regia_render::RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no GPU adapter (install Mesa lavapipe or use WARP): {err}"),
    };
    let dir = regia_test_utils::unique_temp_dir("first-hour-capture");
    let (mut app, mut shell) = edit_app(&dir);
    let size = [1280, 720];

    let control = render_ui_offscreen(&device, size, 1.0, 3, |ui| {
        shell.ui(ui, app.world_mut(), None);
    })
    .expect("control capture");

    // Start the guided walk-through through the agent protocol (dogfooding Rule 8).
    let started = call(
        app.world_mut(),
        "editor.first_hour",
        json!({ "action": "start", "from": "help_menu" }),
    );
    assert_eq!(started["active"], true);
    assert_eq!(started["step_id"], "new_level");

    let active = render_ui_offscreen(&device, size, 1.0, 3, |ui| {
        shell.ui(ui, app.world_mut(), None);
    })
    .expect("active step 0 capture");

    let highlight_rect = app
        .world()
        .resource::<FirstHourGuide>()
        .highlight_rect()
        .expect("File menu header highlight rect recorded");
    let color = regia_editor::theme::tokens(app.world()).accents.log_info;
    let highlight_hits = count_color_near_rect(&active, highlight_rect, color, 6.0);
    assert!(
        highlight_hits >= 20,
        "expected highlighted outline pixels near {highlight_rect:?}, got {highlight_hits}"
    );
    assert!(
        diff_pixels(&control, &active) > 5_000,
        "step panel and highlight visibly change the editor frame"
    );

    // Advance to the Play step (step 7) via the agent method to verify toolbar highlight too.
    for _ in 0..7 {
        call(app.world_mut(), "editor.first_hour", json!({ "action": "next" }));
    }
    let play_step = render_ui_offscreen(&device, size, 1.0, 3, |ui| {
        shell.ui(ui, app.world_mut(), None);
    })
    .expect("play step capture");
    let play_rect = app
        .world()
        .resource::<FirstHourGuide>()
        .highlight_rect()
        .expect("Play button highlight rect recorded");
    let play_hits = count_color_near_rect(&play_step, play_rect, color, 6.0);
    assert!(
        play_hits >= 20,
        "expected Play toolbar highlight pixels near {play_rect:?}, got {play_hits}"
    );

    if let Ok(out_dir) = std::env::var("REGIA_FIRST_HOUR_SHOTS") {
        let out_dir = std::path::PathBuf::from(out_dir);
        std::fs::create_dir_all(&out_dir).expect("shots dir");
        std::fs::write(
            out_dir.join("step0-file-header.png"),
            png_bytes(&active).expect("encode step0 png"),
        )
        .expect("write step0");
        std::fs::write(
            out_dir.join("step7-play-toolbar.png"),
            png_bytes(&play_step).expect("encode step7 png"),
        )
        .expect("write step7");
    }
}
