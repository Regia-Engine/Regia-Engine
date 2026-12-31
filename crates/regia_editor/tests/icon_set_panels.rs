// SPDX-License-Identifier: MPL-2.0
//! Panel-level and offscreen pixel acceptance tests for the editor icon set (VIS-03, ADR-14473):
//!
//! 1. Outliner rows paint vector shapes from `icon_set` (no kind/role glyph text) for lights,
//!    meshes, cameras, custom kinds and unclassified entities, keep custom kind colors and the
//!    unclassified marker at or above 3:1 contrast on light themes, and follow
//!    `appearance.icon_saturation`.
//! 2. Content Browser grid tiles and list rows paint vector shapes from `icon_set` (no text glyph
//!    prefixes) and keep selected-tile icons at or above 3:1 contrast against the selection fill
//!    on dark and light themes.
//! 3. Preferences exposes `appearance.icon_saturation` as a named, keyboard-reachable control
//!    whose edits update `EditorPreferences` and `icon_set::saturation` live, matching
//!    `editor.prefs_set` and `editor.icon_set`.
//! 4. Offscreen lavapipe renders of the icon families and panels under `default`, `paper` and
//!    `regia-light` show rasterized icon pixels with >= 3:1 contrast against the rendered panel.
//! 5. The Content Browser's per-row icon lookup (`icon_set::for_asset_path`) does not allocate.

#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::path::Path;

use regia_app::prelude::*;
use regia_audio::AudioEmitter;
use regia_editor::a11y_audit::{contrast_ratio, over, unnamed_widgets, widget_names};
use regia_editor::content::{ContentBrowserState, ContentView, content_browser_panel};
use regia_editor::content_actions::ContentSelection;
use regia_editor::editor_prefs::{EditorPreferences, PrefValue};
use regia_editor::icon_colors::MIN_ICON_CONTRAST;
use regia_editor::icon_set::{
    IconFamily, IconId, IconSurface, SATURATION_PREF, family_color, paint, saturation,
};
use regia_editor::kind_icons;
use regia_editor::level_io;
use regia_editor::outliner::outliner_panel;
use regia_editor::pick_stack::{PickStackPopup, StackEntry, popup_ui};
use regia_editor::prefs_panel::{PrefsPanelState, preferences_panel};
use regia_editor::selection::RegionMode;
use regia_editor::theme::{self, ThemeTokens};
use regia_editor::ui_capture::{png_bytes, render_ui_offscreen};
use regia_render::{Camera, MeshSource, PointLight, RenderDevice};
use regia_scene::kind::{EntityKind, KindAppExt as _, KindMeta};
use regia_scene::prelude::Transform;
use regia_test_utils::{unique_temp_dir, write_atomic};
use serde_json::{Value, json};

thread_local! {
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static ALLOCS: Cell<u64> = const { Cell::new(0) };
}

/// Counts this thread's allocations; the tests of this binary run on separate threads, so each
/// reads only its own work.
struct Counting;

// SAFETY: forwards to the system allocator unchanged; the counter is a thread-local `Cell`.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCS.try_with(|c| c.set(c.get() + 1));
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let _ = ALLOCS.try_with(|c| c.set(c.get() + 1));
        // SAFETY: same contract as the caller's.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

#[derive(Component, Reflect, Default)]
#[reflect(Component, Default)]
struct BrightLamp;

impl EntityKind for BrightLamp {
    const KIND: KindMeta =
        KindMeta::new("BrightLamp", "light", [0xff, 0xc8, 0x00], "A bright yellow lamp").category("Props");
}

#[derive(Debug, Clone)]
struct DrawnShape {
    rect: egui::Rect,
    color: egui::Color32,
    is_vector_icon_prim: bool,
    /// A rect's fill (transparent for every other shape).
    fill: egui::Color32,
}

#[derive(Debug, Clone)]
struct DrawnText {
    rect: egui::Rect,
    text: String,
    color: egui::Color32,
}

fn path_stroke_color(stroke: &egui::epaint::PathStroke) -> Option<egui::Color32> {
    match stroke.color {
        egui::epaint::ColorMode::Solid(c) if c != egui::Color32::TRANSPARENT => Some(c),
        _ => None,
    }
}

fn collect_shapes(shape: &egui::Shape, vectors: &mut Vec<DrawnShape>, texts: &mut Vec<DrawnText>) {
    match shape {
        egui::Shape::Vec(list) => {
            for s in list {
                collect_shapes(s, vectors, texts);
            }
        }
        egui::Shape::Text(t) => {
            let color = t
                .override_text_color
                .or_else(|| t.galley.job.sections.first().map(|s| s.format.color))
                .unwrap_or(egui::Color32::TRANSPARENT);
            texts.push(DrawnText {
                rect: shape.visual_bounding_rect(),
                text: t.galley.text().to_owned(),
                color,
            });
        }
        egui::Shape::Circle(c) => {
            let color = if c.fill != egui::Color32::TRANSPARENT {
                c.fill
            } else {
                c.stroke.color
            };
            if color != egui::Color32::TRANSPARENT {
                vectors.push(DrawnShape {
                    rect: shape.visual_bounding_rect(),
                    color,
                    is_vector_icon_prim: true,
                    fill: egui::Color32::TRANSPARENT,
                });
            }
        }
        egui::Shape::LineSegment { stroke, .. } => {
            if stroke.color != egui::Color32::TRANSPARENT {
                vectors.push(DrawnShape {
                    rect: shape.visual_bounding_rect(),
                    color: stroke.color,
                    is_vector_icon_prim: true,
                    fill: egui::Color32::TRANSPARENT,
                });
            }
        }
        egui::Shape::Path(p) => {
            let color = if p.fill != egui::Color32::TRANSPARENT {
                Some(p.fill)
            } else {
                path_stroke_color(&p.stroke)
            };
            if let Some(color) = color {
                vectors.push(DrawnShape {
                    rect: shape.visual_bounding_rect(),
                    color,
                    is_vector_icon_prim: true,
                    fill: egui::Color32::TRANSPARENT,
                });
            }
        }
        egui::Shape::Rect(r) => {
            let color = if r.stroke.color != egui::Color32::TRANSPARENT && r.stroke.width > 0.0 {
                Some(r.stroke.color)
            } else if r.fill != egui::Color32::TRANSPARENT {
                Some(r.fill)
            } else {
                None
            };
            if let Some(color) = color {
                vectors.push(DrawnShape {
                    rect: r.rect,
                    color,
                    is_vector_icon_prim: false,
                    fill: r.fill,
                });
            }
        }
        _ => {}
    }
}

fn run_frame_at(
    ctx: &egui::Context,
    size: egui::Vec2,
    time: Option<f64>,
    events: Vec<egui::Event>,
    mut draw: impl FnMut(&mut egui::Ui),
) -> (egui::FullOutput, Vec<DrawnShape>, Vec<DrawnText>) {
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
        time,
        events,
        ..Default::default()
    };
    let mut output = ctx.run_ui(raw, |ui| {
        egui::CentralPanel::default().show(ui, |ui| draw(ui));
    });
    output.textures_delta.clear();
    let mut vectors = Vec::new();
    let mut texts = Vec::new();
    for clipped in &output.shapes {
        collect_shapes(&clipped.shape, &mut vectors, &mut texts);
    }
    (output, vectors, texts)
}

fn run_frame(
    ctx: &egui::Context,
    size: egui::Vec2,
    events: Vec<egui::Event>,
    draw: impl FnMut(&mut egui::Ui),
) -> (egui::FullOutput, Vec<DrawnShape>, Vec<DrawnText>) {
    run_frame_at(ctx, size, None, events, draw)
}

fn builtin_tokens(name: &str) -> ThemeTokens {
    theme::builtin_editor_theme(name)
        .unwrap_or_else(|err| panic!("{name}: {err}"))
        .0
}

fn make_outliner_app(theme_name: &str, sat: f64) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.register_kind::<BrightLamp>();
    let open = level_io::new_level(app.world_mut());
    app.world_mut().insert_resource(open);
    let tokens = builtin_tokens(theme_name);
    app.world_mut().insert_resource(tokens);
    let mut prefs = EditorPreferences::default();
    prefs
        .set(SATURATION_PREF, &PrefValue::Float(sat))
        .expect("set saturation");
    app.world_mut().insert_resource(prefs);

    let world = app.world_mut();
    world.spawn((Name::new("YellowLamp"), BrightLamp, PointLight::default()));
    world.spawn((Name::new("MainLight"), PointLight::default()));
    world.spawn((
        Name::new("HeroMesh"),
        Transform::default(),
        MeshSource::new(MeshSource::BUILTIN_CUBE, ""),
    ));
    world.spawn((Name::new("MainCamera"), Transform::default(), Camera::default()));
    world.spawn((
        Name::new("OddCombo"),
        Transform::default(),
        PointLight::default(),
        AudioEmitter::default(),
    ));
    world.spawn((Name::new("PlainGroup"), Transform::default()));
    app.update();
    app
}

/// Outliner rows draw vector shapes from `icon_set` (no kind/role glyph text), keep custom kind
/// colors and the unclassified `?` marker readable (>= 3:1) on light themes, and honor
/// `appearance.icon_saturation`.
#[test]
fn outliner_rows_paint_vector_icons_and_keep_light_themes_readable() {
    let paper = builtin_tokens("paper");
    let panel = over(paper.panel, egui::Color32::BLACK);
    let mut app = make_outliner_app("paper", 1.0);
    let ctx = egui::Context::default();
    theme::apply(&ctx, &paper);
    // Warm up layout, then inspect the settled frame.
    let size = egui::vec2(480.0, 420.0);
    let _ = run_frame(&ctx, size, Vec::new(), |ui| outliner_panel(ui, app.world_mut()));
    let (_, vectors, texts) = run_frame(&ctx, size, Vec::new(), |ui| outliner_panel(ui, app.world_mut()));

    // No kind/role text glyph should be drawn as text in the Outliner rows.
    for forbidden in [
        kind_icons::glyph("light"),
        kind_icons::glyph("point"),
        kind_icons::glyph("mesh"),
        kind_icons::glyph("camera"),
    ] {
        assert!(
            !texts.iter().any(|t| t.text.contains(forbidden)),
            "Outliner drew legacy text glyph {forbidden:?} instead of vector icon:\n{texts:#?}"
        );
    }

    // Helper: vector icon primitives positioned on the same horizontal band as the row label,
    // immediately to the left of the label text.
    let row_icon_shapes = |label: &str| -> Vec<&DrawnShape> {
        let row_text = texts
            .iter()
            .find(|t| t.text == label)
            .unwrap_or_else(|| panic!("row label {label:?} not found in {texts:#?}"));
        let band_y = row_text.rect.center().y;
        let max_x = row_text.rect.min.x;
        let min_x = (max_x - 56.0).max(0.0);
        vectors
            .iter()
            .filter(|s| {
                s.is_vector_icon_prim
                    && (s.rect.center().y - band_y).abs() <= 12.0
                    && s.rect.min.x >= min_x
                    && s.rect.max.x <= max_x + 2.0
            })
            .collect()
    };

    for label in ["YellowLamp", "MainLight", "HeroMesh", "MainCamera", "OddCombo"] {
        let shapes = row_icon_shapes(label);
        assert!(
            !shapes.is_empty(),
            "Outliner row {label:?} painted no vector icon shapes"
        );
        for shape in &shapes {
            let contrast = contrast_ratio(shape.color, panel);
            assert!(
                contrast >= MIN_ICON_CONTRAST,
                "Outliner row {label:?} icon color {:?} has contrast {contrast:.2} (< {MIN_ICON_CONTRAST}) on paper {panel:?}",
                shape.color
            );
        }
    }

    // Plain group node has no kind and no role, so it draws no icon primitives before its label.
    assert!(
        row_icon_shapes("PlainGroup").is_empty(),
        "PlainGroup should not paint an icon"
    );

    // Unclassified `?` marker on `OddCombo` must also stay readable (>= 3:1) on `paper`.
    let q_mark = texts
        .iter()
        .find(|t| t.text == "?")
        .expect("unclassified ? marker drawn for OddCombo");
    let q_contrast = contrast_ratio(q_mark.color, panel);
    assert!(
        q_contrast >= MIN_ICON_CONTRAST,
        "unclassified ? color {:?} has contrast {q_contrast:.2} on paper {panel:?}",
        q_mark.color
    );

    // Setting `appearance.icon_saturation = 0.0` desaturates role icons to gray while staying >= 3:1.
    app.world_mut()
        .resource_mut::<EditorPreferences>()
        .set(SATURATION_PREF, &PrefValue::Float(0.0))
        .expect("desaturate");
    let (_, gray_vectors, gray_texts) =
        run_frame(&ctx, size, Vec::new(), |ui| outliner_panel(ui, app.world_mut()));
    let mesh_label = gray_texts
        .iter()
        .find(|t| t.text == "HeroMesh")
        .expect("HeroMesh");
    let mesh_shapes: Vec<&DrawnShape> = gray_vectors
        .iter()
        .filter(|s| {
            s.is_vector_icon_prim
                && (s.rect.center().y - mesh_label.rect.center().y).abs() <= 12.0
                && s.rect.min.x >= (mesh_label.rect.min.x - 56.0).max(0.0)
                && s.rect.max.x <= mesh_label.rect.min.x + 2.0
        })
        .collect();
    assert!(!mesh_shapes.is_empty(), "HeroMesh vector icon painted at sat=0");
    for s in mesh_shapes {
        assert_eq!(
            s.color.r(),
            s.color.g(),
            "desaturated icon is gray: {:?}",
            s.color
        );
        assert_eq!(
            s.color.g(),
            s.color.b(),
            "desaturated icon is gray: {:?}",
            s.color
        );
        assert!(contrast_ratio(s.color, panel) >= MIN_ICON_CONTRAST);
    }
}

fn write_asset(root: &Path, rel: &str, bytes: &[u8]) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
    write_atomic(&path, bytes).expect("write");
}

fn content_world(root: &Path, theme_name: &str, grid: bool) -> (World, ContentBrowserState) {
    let mut app = App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    let mut world = std::mem::take(app.world_mut());
    let open = level_io::new_level(&mut world);
    world.insert_resource(open);
    world.insert_resource(builtin_tokens(theme_name));
    world.insert_resource(EditorPreferences::default());
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(root.to_path_buf()),
    });
    world.insert_resource(ContentView { grid, tile: 96.0 });
    let state = ContentBrowserState {
        project_root: Some(root.to_path_buf()),
        folder: "assets".to_owned(),
        ..Default::default()
    };
    (world, state)
}

fn draw_content(
    ctx: &egui::Context,
    world: &mut World,
    state: &mut ContentBrowserState,
) -> (Vec<DrawnShape>, Vec<DrawnText>) {
    let mut open = world
        .remove_resource::<level_io::OpenLevel>()
        .expect("open level");
    let (_, vectors, texts) = run_frame(ctx, egui::vec2(960.0, 640.0), Vec::new(), |ui| {
        content_browser_panel(ui, world, state, &mut open);
    });
    world.insert_resource(open);
    (vectors, texts)
}

/// Content Browser grid tiles and list rows paint vector icons from `icon_set` (never the old text
/// glyphs) and selected tiles stay readable (>= 3:1) against the selection background on both dark
/// and light themes.
#[test]
fn content_browser_grid_and_list_paint_vector_icons_and_selected_tiles_stay_readable() {
    let root = unique_temp_dir("icon_set_content");
    write_asset(&root, "assets/arena.level.ron", b"(format_version: 1)");
    write_asset(&root, "assets/crate.prefab.ron", b"(format_version: 1)");
    write_asset(&root, "assets/sfx.cue.ron", b"(format_version: 1)");
    write_asset(&root, "assets/hud.ui.ron", b"(format_version: 1)");
    write_asset(&root, "assets/items.table.ron", b"(format_version: 1)");
    write_asset(&root, "assets/hero.animgraph.ron", b"(format_version: 1)");

    let legacy_glyphs = ["\u{1f5fa}", "\u{1f4e6}", "\u{25b6}", "\u{00b7}"];

    // Grid view under both `default` (white selection fill!) and `paper` (dark selection fill!).
    for theme_name in ["default", "paper"] {
        let tokens = builtin_tokens(theme_name);
        let (mut world, mut state) = content_world(&root, theme_name, true);
        let mut selection = ContentSelection::default();
        selection.set(["assets/sfx.cue.ron".to_owned()]);
        world.insert_resource(selection);

        let ctx = egui::Context::default();
        theme::apply(&ctx, &tokens);
        let _ = draw_content(&ctx, &mut world, &mut state);
        let (vectors, texts) = draw_content(&ctx, &mut world, &mut state);

        for glyph in legacy_glyphs {
            assert!(
                !texts
                    .iter()
                    .any(|t| t.text == glyph || t.text.starts_with(&format!("{glyph} "))),
                "{theme_name} grid drew legacy glyph {glyph:?}:\n{texts:#?}"
            );
        }

        // Locate the selected tile's picture rect (painted with `selection.bg_fill` = `tokens.signal`).
        let selected_bg = over(tokens.signal, over(tokens.panel, egui::Color32::BLACK));
        let selected_tile = vectors
            .iter()
            .find(|s| {
                !s.is_vector_icon_prim
                    && s.color == tokens.signal
                    && s.rect.width() >= 80.0
                    && s.rect.height() >= 80.0
            })
            .unwrap_or_else(|| panic!("{theme_name}: selected tile background rect not found"));
        let tile_icons: Vec<&DrawnShape> = vectors
            .iter()
            .filter(|s| s.is_vector_icon_prim && selected_tile.rect.contains(s.rect.center()))
            .collect();
        assert!(
            !tile_icons.is_empty(),
            "{theme_name}: selected grid tile painted no vector icon primitives"
        );
        for s in tile_icons {
            let contrast = contrast_ratio(s.color, selected_bg);
            assert!(
                contrast >= MIN_ICON_CONTRAST,
                "{theme_name}: selected tile icon color {:?} has contrast {contrast:.2} against selection fill {selected_bg:?}",
                s.color
            );
        }

        // Unselected tiles also paint vector icons readable against `tokens.shade` (faint_bg_color).
        let panel = over(tokens.panel, egui::Color32::BLACK);
        let tile_bg = over(tokens.shade, panel);
        let unselected_tiles: Vec<&DrawnShape> = vectors
            .iter()
            .filter(|s| {
                !s.is_vector_icon_prim
                    && s.color == tokens.shade
                    && s.rect.width() >= 80.0
                    && s.rect.height() >= 80.0
            })
            .collect();
        assert!(
            unselected_tiles.len() >= 5,
            "{theme_name}: expected >= 5 unselected tiles, got {}",
            unselected_tiles.len()
        );
        for tile in unselected_tiles {
            let prims: Vec<&DrawnShape> = vectors
                .iter()
                .filter(|s| s.is_vector_icon_prim && tile.rect.contains(s.rect.center()))
                .collect();
            assert!(
                !prims.is_empty(),
                "{theme_name}: unselected tile {:?} painted no vector icon",
                tile.rect
            );
            for p in prims {
                let contrast = contrast_ratio(p.color, tile_bg);
                assert!(
                    contrast >= MIN_ICON_CONTRAST,
                    "{theme_name}: tile icon {:?} contrast {contrast:.2} on {tile_bg:?}",
                    p.color
                );
            }
        }
    }

    // List view under `paper`: vector icons beside row labels, no legacy glyph prefixes.
    let paper = builtin_tokens("paper");
    let panel = over(paper.panel, egui::Color32::BLACK);
    let (mut world, mut state) = content_world(&root, "paper", false);
    let ctx = egui::Context::default();
    theme::apply(&ctx, &paper);
    let _ = draw_content(&ctx, &mut world, &mut state);
    let (vectors, texts) = draw_content(&ctx, &mut world, &mut state);
    for glyph in legacy_glyphs {
        assert!(
            !texts.iter().any(|t| t.text.starts_with(&format!("{glyph} "))),
            "list view drew legacy glyph prefix {glyph:?}:\n{texts:#?}"
        );
    }
    for file in ["arena.level.ron", "sfx.cue.ron", "hud.ui.ron", "items.table.ron"] {
        let label = texts
            .iter()
            .find(|t| t.text.contains(file))
            .unwrap_or_else(|| panic!("list row {file} missing"));
        let icon_prims: Vec<&DrawnShape> = vectors
            .iter()
            .filter(|s| {
                s.is_vector_icon_prim
                    && s.rect.height() <= 24.0
                    && (s.rect.center().y - label.rect.center().y).abs() <= 12.0
                    && s.rect.min.x >= (label.rect.min.x - 36.0).max(0.0)
                    && s.rect.max.x <= label.rect.min.x + 2.0
            })
            .collect();
        assert!(
            !icon_prims.is_empty(),
            "list row {file} painted no vector icon primitives"
        );
        for p in icon_prims {
            assert!(
                contrast_ratio(p.color, panel) >= MIN_ICON_CONTRAST,
                "list row {file} icon {:?} unreadable on paper {panel:?}",
                p.color
            );
        }
    }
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

fn focused_label(output: &egui::FullOutput) -> Option<String> {
    let update = output.platform_output.accesskit_update.as_ref()?;
    update
        .nodes
        .iter()
        .find(|(id, _)| *id == update.focus)
        .and_then(|(_, node)| node.label().map(str::to_string))
}

/// Preferences shows `appearance.icon_saturation` as a named, keyboard-reachable control and
/// updates `icon_set::saturation` live; agent parity via `editor.prefs_set` and `editor.icon_set`
/// agrees.
#[test]
fn preferences_icon_saturation_is_keyboard_accessible_named_and_live() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    let mut world = std::mem::take(app.world_mut());
    world.insert_resource(EditorPreferences::default());
    world.insert_resource(ThemeTokens::regia_default());
    world.insert_resource(PrefsPanelState {
        query: "Icon saturation".to_owned(),
        ..Default::default()
    });
    regia_editor::agent_ext::install(&mut world);

    let size = egui::vec2(800.0, 500.0);
    let _ = run_frame(&ctx, size, Vec::new(), |ui| preferences_panel(ui, &mut world));
    let (output, _, _) = run_frame(&ctx, size, Vec::new(), |ui| preferences_panel(ui, &mut world));
    let update = output
        .platform_output
        .accesskit_update
        .as_ref()
        .expect("accesskit update");
    let names = widget_names(update);
    assert!(
        unnamed_widgets(update).is_empty(),
        "unnamed widgets in Preferences: {names:?}"
    );
    assert!(
        names.iter().any(|(_, n)| n == "Icon saturation"),
        "Icon saturation widget missing from AccessKit tree: {names:?}"
    );

    // Reach "Icon saturation" with Tab only, then edit it from the keyboard.
    let mut reached = false;
    let mut seen = Vec::new();
    for _ in 0..25 {
        let (out, _, _) = run_frame(&ctx, size, vec![key_event(egui::Key::Tab)], |ui| {
            preferences_panel(ui, &mut world);
        });
        let label = focused_label(&out).unwrap_or_default();
        if label == "Icon saturation" {
            reached = true;
            break;
        }
        seen.push(label);
    }
    assert!(reached, "Tab never reached Icon saturation: {seen:?}");

    // Tab focus on an egui DragValue activates its inline text edit; replace the text and press
    // Enter to commit the new saturation value live.
    let mut edits = vec![key_event(egui::Key::End)];
    edits.extend((0..8).map(|_| key_event(egui::Key::Backspace)));
    edits.push(egui::Event::Text("0.25".to_owned()));
    let _ = run_frame(&ctx, size, edits, |ui| preferences_panel(ui, &mut world));
    let _ = run_frame(&ctx, size, vec![key_event(egui::Key::Enter)], |ui| {
        preferences_panel(ui, &mut world);
    });

    assert!(
        (saturation(&world) - 0.25).abs() < 0.01,
        "keyboard edit updated icon saturation, got {}",
        saturation(&world)
    );

    // Agent parity: `editor.prefs_set` updates the same pref and `editor.icon_set` reports it.
    let call = |world: &mut World, method: &str, params: Value| match regia_agent::call_local(
        world, method, params, None,
    ) {
        regia_agent::LocalReply::Done(Ok(v)) => v,
        regia_agent::LocalReply::Done(Err(err)) => panic!("{method}: {}", err.message),
        regia_agent::LocalReply::Pending(_) => panic!("{method} must be synchronous"),
    };
    let _ = call(
        &mut world,
        "editor.prefs_set",
        json!({ "values": { SATURATION_PREF: 0.5 } }),
    );
    let report = call(&mut world, "editor.icon_set", json!({}));
    assert_eq!(report["saturation"], json!(0.5));
}

fn pixel_at(image: &egui::ColorImage, x: usize, y: usize) -> egui::Color32 {
    image.pixels[y * image.size[0] + x]
}

fn color_distance(a: egui::Color32, b: egui::Color32) -> i32 {
    (i32::from(a.r()) - i32::from(b.r())).abs()
        + (i32::from(a.g()) - i32::from(b.g())).abs()
        + (i32::from(a.b()) - i32::from(b.b())).abs()
}

/// Offscreen lavapipe pixel test: renders an icon gallery for all 7 families under `default`,
/// `paper` and `regia-light` and measures actual rendered pixel contrast >= 3:1 on screen.
#[test]
fn icon_gallery_pixels_stay_readable_on_default_paper_and_regia_light() {
    let device = RenderDevice::shared_headless()
        .unwrap_or_else(|err| panic!("no GPU adapter (lavapipe or WARP): {err}"));
    let samples: [(IconFamily, IconId); 7] = [
        (IconFamily::Neutral, IconId::Star),
        (IconFamily::TwoD, IconId::Texture),
        (IconFamily::ThreeD, IconId::Cube),
        (IconFamily::Ui, IconId::UiLayout),
        (IconFamily::Audio, IconId::Sound),
        (IconFamily::Data, IconId::Material),
        (IconFamily::Animation, IconId::Anim),
    ];
    let size = [512_u32, 128_u32];
    let cell = 64.0_f32;
    let margin = 16.0_f32;
    let shots_dir = std::env::var_os("REGIA_EDITOR_SHOTS").map(std::path::PathBuf::from);

    for theme_name in ["default", "paper", "regia-light"] {
        let tokens = builtin_tokens(theme_name);
        let image = render_ui_offscreen(&device, size, 1.0, 2, |ui| {
            theme::apply(ui.ctx(), &tokens);
            let frame = egui::Frame::NONE.fill(tokens.panel);
            egui::CentralPanel::default().frame(frame).show(ui, |ui| {
                for (index, &(family, id)) in samples.iter().enumerate() {
                    let x = margin + index as f32 * cell;
                    let rect =
                        egui::Rect::from_min_size(egui::pos2(x + 8.0, margin + 8.0), egui::vec2(48.0, 48.0));
                    let color = family_color(family, &tokens, 1.0, IconSurface::Panel);
                    paint(ui.painter(), rect, id, color);
                }
            });
        })
        .unwrap_or_else(|err| panic!("{theme_name}: {err}"));

        if let Some(dir) = &shots_dir {
            std::fs::create_dir_all(dir).expect("shots dir");
            let bytes = png_bytes(&image).expect("png");
            write_atomic(&dir.join(format!("icon-gallery-{theme_name}.png")), &bytes).expect("write png");
        }

        // Sample the rendered panel background at a corner clear of all icons.
        let bg = pixel_at(&image, 4, 4);
        for (index, &(family, id)) in samples.iter().enumerate() {
            let x0 = (margin + index as f32 * cell) as usize;
            let y0 = margin as usize;
            let mut best_contrast = 0.0_f32;
            let mut non_bg_pixels = 0_usize;
            for y in y0..(y0 + 64) {
                for x in x0..(x0 + 64) {
                    let px = pixel_at(&image, x, y);
                    if color_distance(px, bg) > 12 {
                        non_bg_pixels += 1;
                        let c = contrast_ratio(px, bg);
                        if c > best_contrast {
                            best_contrast = c;
                        }
                    }
                }
            }
            assert!(
                non_bg_pixels >= 40,
                "{theme_name} / {} ({}) drew only {non_bg_pixels} icon pixels",
                family.name(),
                id.name()
            );
            assert!(
                best_contrast >= MIN_ICON_CONTRAST - 0.1,
                "{theme_name} / {} ({}) peak pixel contrast {best_contrast:.2} (< {MIN_ICON_CONTRAST}) against {bg:?}",
                family.name(),
                id.name()
            );
        }
    }
}

/// The viewport pick-stack popup paints vector shapes from `icon_set` beside each entity row
/// instead of embedding legacy text glyphs in the button label, and keeps icons readable on
/// light themes.
#[test]
fn pick_stack_popup_paints_vector_icons_without_glyph_prefix() {
    let paper = builtin_tokens("paper");
    let popup_bg = over(paper.raised, egui::Color32::BLACK);
    let mut world = World::new();
    world.insert_resource(paper.clone());
    world.insert_resource(EditorPreferences::default());
    let light = world.spawn((Name::new("Torch"), PointLight::default())).id();
    let pane = egui::Id::new("pick-stack-test-pane");
    let entry = StackEntry {
        entity: light,
        distance: 3.5,
        glyph: kind_icons::glyph("point"),
        name: "Torch".to_owned(),
        kind: "point".to_owned(),
    };
    world.insert_resource(PickStackPopup::new(
        pane,
        [24.0, 24.0],
        vec![entry],
        RegionMode::Replace,
    ));

    let ctx = egui::Context::default();
    theme::apply(&ctx, &paper);
    let size = egui::vec2(480.0, 320.0);
    // Advance past egui's popup fade-in window so the popup renders at full opacity.
    let _ = run_frame_at(&ctx, size, Some(0.0), Vec::new(), |ui| {
        popup_ui(ui, &mut world, pane)
    });
    let (_, vectors, texts) = run_frame_at(&ctx, size, Some(1.0), Vec::new(), |ui| {
        popup_ui(ui, &mut world, pane)
    });

    let legacy = kind_icons::glyph("point");
    assert!(
        !texts.iter().any(|t| t.text.contains(legacy)),
        "pick-stack popup drew legacy glyph {legacy:?}:\n{texts:#?}"
    );
    let label = texts
        .iter()
        .find(|t| t.text.contains("Torch"))
        .unwrap_or_else(|| panic!("Torch row missing:\n{texts:#?}"));
    let icon_prims: Vec<&DrawnShape> = vectors
        .iter()
        .filter(|s| {
            s.is_vector_icon_prim
                && (s.rect.center().y - label.rect.center().y).abs() <= 12.0
                && s.rect.max.x <= label.rect.min.x + 2.0
        })
        .collect();
    assert!(
        !icon_prims.is_empty(),
        "pick-stack popup row painted no vector icon primitives"
    );
    // The icon sits inside the row's button, on the button's fill.
    let frame = vectors
        .iter()
        .find(|s| {
            !s.is_vector_icon_prim
                && s.fill != egui::Color32::TRANSPARENT
                && s.rect.height() <= 40.0
                && icon_prims.iter().all(|p| s.rect.contains(p.rect.center()))
        })
        .unwrap_or_else(|| panic!("the pick-stack row icon lies outside the row's button:\n{vectors:#?}"));
    let bg = over(frame.fill, popup_bg);
    for p in &icon_prims {
        let contrast = contrast_ratio(p.color, bg);
        assert!(
            contrast >= MIN_ICON_CONTRAST,
            "pick-stack icon {:?} contrast {contrast:.2} (< {MIN_ICON_CONTRAST}) on {bg:?}",
            p.color
        );
    }

    // A click on the icon picks the row, as a click on its name does.
    let at = icon_prims
        .iter()
        .map(|s| s.rect)
        .reduce(|a, b| a.union(b))
        .expect("icon rect")
        .center();
    let press = |pressed| egui::Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    for (n, events) in [
        vec![egui::Event::PointerMoved(at)],
        vec![press(true)],
        vec![press(false)],
    ]
    .into_iter()
    .enumerate()
    {
        let _ = run_frame_at(&ctx, size, Some(2.0 + n as f64 / 60.0), events, |ui| {
            popup_ui(ui, &mut world, pane)
        });
    }
    let picked = world
        .get_resource::<regia_editor::selection::Selection>()
        .is_some_and(|s| s.contains(light));
    assert!(
        picked,
        "a click on the pick-stack row icon at {at:?} did not pick the row"
    );
}

/// The Content Browser calls `icon_set::for_asset_path` for every visible list row and grid tile,
/// on both of egui's passes, every frame: the lookup must classify a path without allocating
/// (no lowercase copy of the path per call), whatever its case and whichever table answers.
#[test]
fn content_row_icon_lookup_does_not_allocate() {
    const PATHS: [&str; 13] = [
        "assets/levels/Arena.LEVEL.RON",
        "assets/props/Crate.prefab.ron",
        "assets/props/Crate_Blue.variant.ron",
        "assets/meshes/Rock.GLB",
        "assets/textures/Bark.PNG",
        "assets/materials/Bark.matgraph.ron",
        "assets/audio/Wind.Ogg",
        "assets/anim/Walk.BVH",
        "assets/ai/Guard.goap.ron",
        "assets/rigs/Hand.RigGraph.ron",
        "assets/notes/readme.txt",
        "assets/no_extension",
        "",
    ];
    let expected = PATHS.map(regia_editor::icon_set::for_asset_path);
    assert_eq!(expected[0], IconId::Level, "mixed-case suffixes still classify");
    assert_eq!(expected[3], IconId::Cube);
    assert_eq!(expected[10], IconId::File);
    let before = ALLOCS.with(Cell::get);
    let mut got = [IconId::File; PATHS.len()];
    for _ in 0..4 {
        for (slot, path) in got.iter_mut().zip(PATHS) {
            *slot = regia_editor::icon_set::for_asset_path(std::hint::black_box(path));
        }
    }
    let spent = ALLOCS.with(Cell::get) - before;
    assert_eq!(got, expected);
    assert_eq!(
        spent,
        0,
        "classifying {} asset paths four times allocated {spent} times: every visible Content \
         Browser row pays that on each of egui's two passes per frame",
        PATHS.len()
    );
}

/// Draws one Content Browser frame with `events` and returns its shapes and texts.
fn draw_content_with(
    ctx: &egui::Context,
    world: &mut World,
    state: &mut ContentBrowserState,
    events: Vec<egui::Event>,
) -> (Vec<DrawnShape>, Vec<DrawnText>) {
    let mut open = world
        .remove_resource::<level_io::OpenLevel>()
        .expect("open level");
    let (_, vectors, texts) = run_frame(ctx, egui::vec2(960.0, 640.0), events, |ui| {
        content_browser_panel(ui, world, state, &mut open);
    });
    world.insert_resource(open);
    (vectors, texts)
}

/// The vector icon primitives painted left of the list row whose label holds `file`.
fn list_row_icon<'a>(vectors: &'a [DrawnShape], texts: &[DrawnText], file: &str) -> Vec<&'a DrawnShape> {
    let label = texts
        .iter()
        .find(|t| t.text.contains(file))
        .unwrap_or_else(|| panic!("list row {file} missing"));
    vectors
        .iter()
        .filter(|s| {
            s.is_vector_icon_prim
                && s.rect.height() <= 24.0
                && (s.rect.center().y - label.rect.center().y).abs() <= 12.0
                && s.rect.min.x >= (label.rect.min.x - 36.0).max(0.0)
                && s.rect.max.x <= label.rect.min.x + 2.0
        })
        .collect()
}

/// A list row's icon is part of the row's button: a click on the icon selects the asset (as a
/// click on its name does), and once selected the icon sits on the selection fill and stays
/// readable against it on the dark default theme (light selection fill) and on paper.
#[test]
fn content_list_icon_is_part_of_the_row_button() {
    let root = unique_temp_dir("icon_set_content_click");
    write_asset(&root, "assets/arena.level.ron", b"(format_version: 1)");
    write_asset(&root, "assets/crate.prefab.ron", b"(format_version: 1)");
    for theme_name in ["default", "paper"] {
        let tokens = builtin_tokens(theme_name);
        let (mut world, mut state) = content_world(&root, theme_name, false);
        world.insert_resource(ContentSelection::default());
        let ctx = egui::Context::default();
        theme::apply(&ctx, &tokens);
        let _ = draw_content_with(&ctx, &mut world, &mut state, Vec::new());
        let (vectors, texts) = draw_content_with(&ctx, &mut world, &mut state, Vec::new());
        let icon = list_row_icon(&vectors, &texts, "crate.prefab.ron");
        assert!(!icon.is_empty(), "{theme_name}: list row painted no vector icon");
        let at = icon
            .iter()
            .map(|s| s.rect)
            .reduce(|a, b| a.union(b))
            .expect("icon rect")
            .center();

        let press = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let _ = draw_content_with(&ctx, &mut world, &mut state, vec![egui::Event::PointerMoved(at)]);
        let _ = draw_content_with(&ctx, &mut world, &mut state, vec![press(true)]);
        let _ = draw_content_with(&ctx, &mut world, &mut state, vec![press(false)]);
        let _ = draw_content_with(&ctx, &mut world, &mut state, Vec::new());
        let selection = world.resource::<ContentSelection>();
        assert!(
            selection.contains("assets/crate.prefab.ron"),
            "{theme_name}: a click on the row icon at {at:?} did not select the asset (selection \
             {:?})",
            selection.paths()
        );

        // Move the pointer away so the row shows the plain selection fill.
        let away = egui::pos2(950.0, 630.0);
        let _ = draw_content_with(
            &ctx,
            &mut world,
            &mut state,
            vec![egui::Event::PointerMoved(away)],
        );
        let (vectors, texts) = draw_content_with(&ctx, &mut world, &mut state, Vec::new());
        let icon = list_row_icon(&vectors, &texts, "crate.prefab.ron");
        assert!(
            !icon.is_empty(),
            "{theme_name}: selected list row painted no vector icon"
        );
        // The row button's frame: a rect no taller than a row that holds the icon.
        let frame = vectors.iter().find(|s| {
            !s.is_vector_icon_prim
                && s.rect.height() <= 40.0
                && icon.iter().all(|p| s.rect.contains(p.rect.center()))
        });
        assert!(
            frame.is_some(),
            "{theme_name}: the icon of the selected row lies outside the row's button frame"
        );
        let selection_fill = ctx.global_style().visuals.selection.bg_fill;
        let bg = over(selection_fill, over(tokens.panel, egui::Color32::BLACK));
        for p in icon {
            let contrast = contrast_ratio(p.color, bg);
            assert!(
                contrast >= MIN_ICON_CONTRAST,
                "{theme_name}: selected row icon {:?} has contrast {contrast:.2} on the selection \
                 fill {bg:?}",
                p.color
            );
        }
    }
}

/// The allocations of the cheapest of four steady Outliner frames over `rows` mesh entities, every
/// row colored or none (after four warm-up frames).
fn outliner_steady_allocs(rows: usize, colored: bool) -> u64 {
    let mut app = make_outliner_app("default", 1.0);
    let world = app.world_mut();
    let entities: Vec<Entity> = (0..rows)
        .map(|i| {
            world
                .spawn((
                    regia_scene::prelude::EntityGuid(regia_core::id::Guid::new_random()),
                    Name::new(format!("Rock {i:02}")),
                    Transform::default(),
                    MeshSource::new(MeshSource::BUILTIN_CUBE, ""),
                ))
                .id()
        })
        .collect();
    if colored {
        for entity in entities {
            regia_editor::outliner_columns::set_row_color(world, entity, Some("sky")).expect("row color");
        }
    }
    app.update();
    let ctx = egui::Context::default();
    theme::apply(&ctx, &builtin_tokens("default"));
    ctx.all_styles_mut(|style| style.animation_time = 0.0);
    let mut best = u64::MAX;
    for n in 0_u32..8 {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(700.0, 1600.0),
            )),
            time: Some(f64::from(n) / 60.0),
            predicted_dt: 1.0 / 60.0,
            ..Default::default()
        };
        let before = ALLOCS.with(Cell::get);
        let mut out = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default().show(ui, |ui| outliner_panel(ui, app.world_mut()));
        });
        out.textures_delta.clear();
        drop(out);
        let spent = ALLOCS.with(Cell::get) - before;
        if n >= 4 {
            best = best.min(spent);
        }
    }
    best
}

/// A row color must not cost the Outliner allocations per visible row: the tint fill and the row
/// icon (colored against that fill) read the color name and the guid key without copying them.
#[test]
fn outliner_row_colors_do_not_allocate_per_row() {
    const ROWS: usize = 24;
    let plain = outliner_steady_allocs(ROWS, false);
    let colored = outliner_steady_allocs(ROWS, true);
    assert!(
        colored < plain + ROWS as u64,
        "a steady Outliner frame allocated {plain} times with {ROWS} plain rows and {colored} times \
         with the same rows colored: the row color costs allocations per row"
    );
}
