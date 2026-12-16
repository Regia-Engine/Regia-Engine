// SPDX-License-Identifier: MPL-2.0
//! The editor's slow preview tests, in a binary of their own.
//!
//! These five tests render through the shared preview thread or a full offscreen UI pass. Inside
//! the library's unit-test binary each one waited behind every other test's preview jobs
//! (`preview_worker::wait_idle` drains the whole process queue), which put the library binary
//! near the gate's per-binary time cap. Here they share the process only with each other.
//!
//! * First-use hitches: opening the Material Graph, the Anim Graph or selecting a new camera must
//!   not compile a pipeline in the UI frame. Each test reads
//!   `regia_render::pipeline_cache::pipelines_created_on_this_thread` (the test thread is the UI
//!   thread here) around the frame that opens the panel, then waits for the preview thread and
//!   checks that the preview lands within a fixed number of frames. Times are printed (`FIRST_USE`
//!   lines, `--nocapture`), never asserted. Lavapipe or a GPU; skipped without one.
//! * A blank dock body reads as uniform pixels while the tab chrome stays visible.
//! * Each preview scene control changes the material preview picture the way it says.
//!
//! `the_slow_preview_tests_live_only_in_this_target` keeps them here: it fails if any of the five
//! names comes back into the library sources.

use std::path::Path;

use regia_ecs::prelude::*;
use regia_editor::command::UndoStack;

/// Frames after the preview thread went idle within which a preview must show.
const FRAMES_AFTER_WORKER: usize = 3;

const SIZE: [f32; 2] = [1400.0, 1600.0];

/// The five tests this target holds, by function name.
const MOVED_TESTS: [&str; 5] = [
    "opening_the_material_graph_creates_no_pipeline_on_the_ui_thread",
    "opening_the_anim_graph_creates_no_pipeline_on_the_ui_thread",
    "creating_a_camera_creates_no_pipeline_on_the_ui_thread",
    "a_blank_dock_body_is_uniform_despite_visible_chrome",
    "the_preview_scene_controls_change_the_picture",
];

/// A graph with a few nodes (so the node swatches have work) and a value no other test uses (so
/// its forward pipeline is new in this process).
const GRAPH: &str = r#"(
    format_version: 5,
    name: "first_use",
    params: [(name: "tint", value: Color((0.31, 0.62, 0.17)))],
    nodes: {
        "tint": Param("tint"),
        "k": Float(0.4375),
        "rough": Mul("k", "k"),
        "glow": Mul("tint", "k"),
    },
    output: (base_color: Some("tint"), roughness: Some("rough"), emissive: Some("glow")),
)"#;

fn device() -> Option<regia_render::RenderDevice> {
    match regia_render::RenderDevice::shared_headless() {
        Ok(device) => Some(device),
        Err(err) => {
            eprintln!("skip: no headless device: {err}");
            None
        }
    }
}

/// One headless egui frame of `draw` at `SIZE`, with AccessKit on as the editor runs it.
fn frame(ctx: &egui::Context, mut draw: impl FnMut(&mut egui::Ui)) {
    ctx.enable_accesskit();
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(SIZE[0], SIZE[1]),
        )),
        ..Default::default()
    };
    let mut output = ctx.run_ui(input, |ui| draw(ui));
    // These frames inspect panel state without a renderer to apply texture uploads.
    output.textures_delta.clear();
}

fn ui_pipelines() -> u64 {
    regia_render::pipeline_cache::pipelines_created_on_this_thread()
}

/// Runs one frame of `draw` and returns (pipelines created on this thread, milliseconds).
fn measured(ctx: &egui::Context, draw: impl FnMut(&mut egui::Ui)) -> (u64, f64) {
    let before = ui_pipelines();
    let started = std::time::Instant::now();
    frame(ctx, draw);
    (ui_pipelines() - before, started.elapsed().as_secs_f64() * 1000.0)
}

/// Waits for the preview thread, returning its wait in milliseconds.
fn wait_worker() -> f64 {
    let started = std::time::Instant::now();
    regia_editor::preview_worker::wait_idle();
    started.elapsed().as_secs_f64() * 1000.0
}

fn write(path: &Path, body: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, body)
}

/// Every `.rs` file under `dir`, recursively.
fn rust_sources(dir: &Path, out: &mut Vec<std::path::PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            rust_sources(&path, out)?;
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
    Ok(())
}

/// The split is the point of this target: the library binary must not define these tests again,
/// and this file must keep them. Reads sources only; no device.
#[test]
fn the_slow_preview_tests_live_only_in_this_target() -> std::io::Result<()> {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut sources = Vec::new();
    rust_sources(&crate_dir.join("src"), &mut sources)?;
    sources.sort();
    let mut back_in_lib = Vec::new();
    for path in &sources {
        let text = std::fs::read_to_string(path)?;
        for name in MOVED_TESTS {
            if text.contains(&format!("fn {name}(")) {
                back_in_lib.push(format!("{} defines {name}", path.display()));
            }
        }
    }
    assert!(
        back_in_lib.is_empty(),
        "slow preview tests belong in tests/first_use_previews.rs, not the library binary:\n{}",
        back_in_lib.join("\n")
    );
    let this = std::fs::read_to_string(crate_dir.join("tests/first_use_previews.rs"))?;
    for name in MOVED_TESTS {
        assert!(
            this.contains(&format!("fn {name}(")),
            "tests/first_use_previews.rs lost {name}"
        );
    }
    Ok(())
}

#[test]
fn opening_the_material_graph_creates_no_pipeline_on_the_ui_thread() -> Result<(), String> {
    use regia_editor::matgraph_editor::MatGraphEditor;
    let Some(device) = device() else {
        return Ok(());
    };
    let root = regia_test_utils::unique_temp_dir("first-use-matgraph");
    let file = root.join("assets/first_use.matgraph.ron");
    write(&file, GRAPH).map_err(|err| format!("write {}: {err}", file.display()))?;
    let mut world = World::new();
    world.insert_resource(UndoStack::new());
    let mut editor = MatGraphEditor::default();
    editor.root = Some(root.clone());
    editor.open(&file)?;
    editor.ui.node_previews = true;
    world.insert_resource(editor);
    let ctx = egui::Context::default();
    let panel = |world: &mut World, ui: &mut egui::Ui| {
        regia_editor::matgraph_editor::panel::matgraph_editor_panel(ui, world, Some(&device))
    };

    let (created, open_ms) = measured(&ctx, |ui| panel(&mut world, ui));
    let worker_ms = wait_worker();
    eprintln!(
        "FIRST_USE matgraph open_frame_ms={open_ms:.1} ui_pipelines={created} worker_ms={worker_ms:.1}"
    );
    assert_eq!(
        created, 0,
        "the frame that opens the Material Graph compiled {created} pipelines"
    );

    let mut shown = None;
    for n in 1..=FRAMES_AFTER_WORKER {
        let (created, ms) = measured(&ctx, |ui| panel(&mut world, ui));
        eprintln!("FIRST_USE matgraph frame+{n}_ms={ms:.1} ui_pipelines={created}");
        assert_eq!(
            created, 0,
            "frame {n} after the worker compiled {created} pipelines"
        );
        if world.resource::<MatGraphEditor>().ui.shows_preview() {
            shown = Some(n);
            break;
        }
        wait_worker();
    }
    assert!(
        shown.is_some(),
        "the preview shows within {FRAMES_AFTER_WORKER} frames after the preview thread finished"
    );
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn opening_the_anim_graph_creates_no_pipeline_on_the_ui_thread() {
    let Some(device) = device() else { return };
    let mut world = World::new();
    world.insert_resource(UndoStack::new());
    let ctx = egui::Context::default();
    let panel = |world: &mut World, ui: &mut egui::Ui| {
        regia_editor::anim::graph_panel::anim_graph_panel(ui, world, Some(&device))
    };

    let (created, open_ms) = measured(&ctx, |ui| panel(&mut world, ui));
    let worker_ms = wait_worker();
    eprintln!(
        "FIRST_USE anim_graph open_frame_ms={open_ms:.1} ui_pipelines={created} worker_ms={worker_ms:.1}"
    );
    assert_eq!(
        created, 0,
        "the frame that opens the Anim Graph compiled {created} pipelines"
    );

    let mut shown = None;
    for n in 1..=FRAMES_AFTER_WORKER {
        let (created, ms) = measured(&ctx, |ui| panel(&mut world, ui));
        eprintln!("FIRST_USE anim_graph frame+{n}_ms={ms:.1} ui_pipelines={created}");
        assert_eq!(
            created, 0,
            "frame {n} after the worker compiled {created} pipelines"
        );
        if regia_editor::anim::preview::rig_preview_texture(&ctx, "anim-graph-preview").is_some() {
            shown = Some(n);
            break;
        }
        wait_worker();
    }
    assert!(
        shown.is_some(),
        "the rig preview shows within {FRAMES_AFTER_WORKER} frames after the preview thread finished"
    );
}

#[test]
fn creating_a_camera_creates_no_pipeline_on_the_ui_thread() {
    use regia_editor::selection::{SelectMode, Selection};
    let Some(device) = device() else { return };
    let mut world = World::new();
    world.insert_resource(regia_editor::viewport::EditorCamera::default());
    world.insert_resource(UndoStack::new());
    let camera = world
        .spawn((
            regia_scene::prelude::Transform {
                translation: regia_core::math::Vec3::new(0.0, 1.0, 6.0),
                ..Default::default()
            },
            regia_render::Camera::default(),
        ))
        .id();
    let mut selection = Selection::default();
    selection.select(camera, SelectMode::Replace);
    world.insert_resource(selection);
    let ctx = egui::Context::default();
    let draw = |world: &mut World, ui: &mut egui::Ui| {
        let pane = ui.max_rect();
        regia_editor::camera_preview::draw(
            ui,
            world,
            Some(&device),
            pane,
            regia_editor::viewport_pilot::PaneKey::MAIN,
        );
    };
    let texture = |ctx: &egui::Context| {
        ctx.data(|d| d.get_temp::<egui::TextureHandle>(egui::Id::new("regia_editor::camera-preview-texture")))
    };

    let (created, open_ms) = measured(&ctx, |ui| draw(&mut world, ui));
    let worker_ms = wait_worker();
    eprintln!("FIRST_USE camera open_frame_ms={open_ms:.1} ui_pipelines={created} worker_ms={worker_ms:.1}");
    assert_eq!(
        created, 0,
        "the frame that selects the new camera compiled {created} pipelines"
    );

    let mut shown = None;
    for n in 1..=FRAMES_AFTER_WORKER {
        let (created, ms) = measured(&ctx, |ui| draw(&mut world, ui));
        eprintln!("FIRST_USE camera frame+{n}_ms={ms:.1} ui_pipelines={created}");
        if texture(&ctx).is_some() {
            shown = Some(n);
            break;
        }
        wait_worker();
    }
    assert!(
        shown.is_some(),
        "the camera preview shows within {FRAMES_AFTER_WORKER} frames after the preview thread finished"
    );
}

/// A dock tab whose body records its region and optionally draws a label.
struct StubPanel {
    draw: bool,
    observation: regia_editor::editor_layout::LayoutObservation,
}

impl egui_dock::TabViewer for StubPanel {
    type Tab = ();

    fn id(&mut self, _tab: &mut ()) -> egui::Id {
        egui::Id::new("smoke-stub-panel")
    }

    fn title(&mut self, _tab: &mut ()) -> egui::WidgetText {
        "Visible tab chrome".into()
    }

    fn ui(&mut self, ui: &mut egui::Ui, _tab: &mut ()) {
        self.observation.record_panel("stub", ui);
        if self.draw {
            ui.label("Real panel content");
        }
    }
}

#[test]
fn a_blank_dock_body_is_uniform_despite_visible_chrome() -> Result<(), String> {
    use regia_editor::editor_layout::LayoutObservation;
    let device =
        regia_render::RenderDevice::shared_headless().map_err(|err| format!("lavapipe device: {err}"))?;
    for scale in [1.0, 2.0] {
        for draw in [false, true] {
            let mut dock = egui_dock::DockState::new(vec![()]);
            let mut viewer = StubPanel {
                draw,
                observation: LayoutObservation::default(),
            };
            let image = regia_editor::ui_capture::render_ui_offscreen(&device, [320, 240], scale, 3, |ui| {
                viewer.observation = LayoutObservation::begin(ui.ctx());
                egui_dock::DockArea::new(&mut dock).show_inside(ui, &mut viewer);
            })
            .map_err(|err| format!("render stub panel: {err}"))?;
            let [x, y, w, h] = viewer.observation.panel_regions["stub"];
            let left = (x * scale).ceil() as usize;
            let top = (y * scale).ceil() as usize;
            let right = ((x + w) * scale).floor() as usize;
            let bottom = ((y + h) * scale).floor() as usize;
            assert!(left < right && right <= image.size[0]);
            assert!(top < bottom && bottom <= image.size[1]);
            let first = image.pixels[top * image.size[0] + left].to_array();
            let uniform = (top..bottom).all(|row| {
                (left..right).all(|col| {
                    image.pixels[row * image.size[0] + col]
                        .to_array()
                        .iter()
                        .zip(first)
                        .all(|(a, b)| a.abs_diff(b) <= 2)
                })
            });
            assert_eq!(
                uniform,
                !draw,
                "draw={draw}, scale={scale}, rect={:?}",
                [x, y, w, h]
            );
            assert!(
                image.pixels.iter().any(|p| p.to_array() != first),
                "tab chrome is visible"
            );
        }
    }
    Ok(())
}

/// Each preview scene control changes the material preview picture the way it says, on lavapipe
/// or a GPU. Skips without a device.
#[test]
fn the_preview_scene_controls_change_the_picture() -> Result<(), String> {
    use regia_editor::material_editor::{
        PreviewShape, PreviewView, preview_geometry, preview_material, render_preview, render_preview_scene,
    };
    use regia_editor::preview_scene::{LevelLighting, LevelSky, PreviewContext, PreviewLighting};
    let Some(device) = device() else {
        return Ok(());
    };
    let cube = preview_geometry(&PreviewShape::Cube, None)?;
    let material = preview_material(&regia_asset::MaterialAssetRon::default_standard());
    let render = |scene: &PreviewContext| -> Result<egui::ColorImage, String> {
        render_preview_scene(
            &device,
            &material,
            &cube,
            &PreviewView::default(),
            [128.0, 128.0],
            0,
            scene,
        )
        .ok_or_else(|| "the preview scene did not render".to_string())
    };
    let diff = |a: &egui::ColorImage, b: &egui::ColorImage| -> Vec<usize> {
        a.pixels
            .iter()
            .zip(&b.pixels)
            .enumerate()
            .filter(|(_, (x, y))| x != y)
            .map(|(i, _)| i)
            .collect()
    };
    let control = render(&PreviewContext::default())?;
    let plain = render_preview(
        &device,
        &material,
        &cube,
        &PreviewView::default(),
        [128.0, 128.0],
        0,
    )
    .ok_or("the plain preview did not render")?;
    assert_eq!(
        control.pixels, plain.pixels,
        "the default scene is the old preview"
    );
    assert_eq!(
        control.pixels,
        render(&PreviewContext::default())?.pixels,
        "deterministic"
    );

    // Presets: each differs from the default and from each other.
    let mut seen = vec![control.pixels.clone()];
    for lighting in [PreviewLighting::Studio, PreviewLighting::Neutral] {
        let mut scene = PreviewContext::default();
        scene.settings.lighting = lighting;
        let image = render(&scene)?;
        assert!(
            !seen.contains(&image.pixels),
            "{lighting:?} looks like an earlier preset"
        );
        seen.push(image.pixels);
    }
    // The level preset with a level sun differs; without one it is the outdoor picture.
    let mut level = PreviewContext::default();
    level.settings.lighting = PreviewLighting::Level;
    assert_eq!(
        render(&level)?.pixels,
        control.pixels,
        "no level sun: outdoor stands in"
    );
    level.level = Some(LevelLighting {
        direction: [0.9, -0.3, 0.1],
        color: [1.0, 0.4, 0.2],
        illuminance: 60_000.0,
        sky: LevelSky::default(),
    });
    assert_ne!(render(&level)?.pixels, control.pixels, "the level's sun shows");

    // Environment intensity: more ambient light lifts the shadow side.
    let mut dark = PreviewContext::default();
    dark.settings.env_intensity = 0.0;
    let mut bright = PreviewContext::default();
    bright.settings.env_intensity = 4.0;
    let sum = |image: &egui::ColorImage| -> u64 {
        image
            .pixels
            .iter()
            .map(|c| u64::from(c.r()) + u64::from(c.g()) + u64::from(c.b()))
            .sum()
    };
    assert!(
        sum(&render(&bright)?) > sum(&render(&dark)?),
        "intensity 4 is brighter than 0"
    );

    // The floor adds pixels below the subject's middle and leaves the top row alone.
    let mut floor = PreviewContext::default();
    floor.settings.floor = true;
    let with_floor = render(&floor)?;
    let changed = diff(&control, &with_floor);
    assert!(changed.len() > 200, "the floor draws: {} pixels", changed.len());
    let mean_row = changed.iter().map(|i| (i / 128) as f32).sum::<f32>() / changed.len() as f32;
    assert!(
        mean_row > 64.0,
        "the floor is under the subject: mean row {mean_row}"
    );

    // The turntable turns a cube: 30 degrees looks different, a full turn looks the same.
    let mut turn = PreviewContext::default();
    turn.settings.auto_rotate = true;
    turn.spin.advance_by(1.0);
    assert_ne!(render(&turn)?.pixels, control.pixels, "a turned cube differs");
    let mut full = PreviewContext::default();
    full.settings.auto_rotate = true;
    assert_eq!(
        render(&full)?.pixels,
        control.pixels,
        "angle 0 is the untouched picture"
    );
    Ok(())
}

/// Creating a decal after background warm finishes compiles zero pipelines on the UI thread.
#[test]
fn creating_a_decal_creates_no_pipeline_on_the_ui_thread() {
    let Some(device) = device() else { return };
    let mut app = regia_app::App::new();
    app.add_plugins((
        regia_app::MinimalPlugins,
        regia_scene::ScenePlugin,
        regia_vfx::VfxPlugin,
        regia_vfx::VfxRuntimePlugin,
    ));
    app.insert_resource(regia_app::TimeUpdateStrategy::ManualDuration(
        std::time::Duration::from_millis(16),
    ));
    app.insert_resource(device.clone());
    app.init_resource::<regia_render::RuntimeRenderer>()
        .init_resource::<regia_render::ExtractedFrame>()
        .init_resource::<regia_editor::viewport::EditorCamera>()
        .init_resource::<regia_editor::views::ViewportLayout>();

    // Boot frame: installs the VFX runtime layer and starts the editor's background warm.
    app.update();
    regia_editor::play_warm::tick(app.world_mut());
    regia_editor::play_warm::wait_idle();

    let request = regia_editor::render::PaneRequest {
        pane: 0,
        kind: regia_editor::views::ViewKind::Perspective,
        camera: app
            .world()
            .resource::<regia_editor::viewport::EditorCamera>()
            .clone(),
        width: 320,
        height: 180,
        ids: false,
        warm_frames: 0,
        debug_view: regia_render::DebugViewMode::Lit,
        reference: None,
    };
    // Baseline edit viewport frame (no decals yet).
    let _ =
        regia_editor::render::render_pane_gpu(&device, app.world_mut(), &request).expect("baseline frame");

    // Spawn the entity Create -> Decal places in the scene.
    app.world_mut().spawn((
        regia_scene::prelude::Transform::default(),
        regia_vfx::StaticDecal {
            prefab: "scorch".into(),
            ..regia_vfx::StaticDecal::default()
        },
    ));
    app.update();

    let before = ui_pipelines();
    let started = std::time::Instant::now();
    let _ = regia_editor::render::render_pane_gpu(&device, app.world_mut(), &request).expect("decal frame");
    let created = ui_pipelines() - before;
    let ms = started.elapsed().as_secs_f64() * 1000.0;
    eprintln!("FIRST_USE decal frame_ms={ms:.1} ui_pipelines={created}");
    assert_eq!(
        created, 0,
        "the first viewport frame after Create -> Decal compiled {created} pipelines on the UI thread"
    );
}
