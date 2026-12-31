// SPDX-License-Identifier: MPL-2.0
//! Offscreen captures of the main editor window with a project open, for a person to review the
//! chrome (ADR-16180): the toolbar, dock tabs, content browser, Output Log and status bar. Each view
//! is taken in Piercing Graphite and Paper at 100 % and 150 % UI scale, plus a narrow window at
//! 100 %. The PNGs go to `REGIA_EDITOR_SHOTS` (default the temp dir) as
//! `chrome_<view>_<theme>_<percent>.png`. Without a golden, the test checks that each capture is
//! painted in the theme's surface and text colors and that the two themes differ.

use std::path::{Path, PathBuf};

use regia_app::prelude::*;
use regia_editor::editor_prefs::{EditorConfigPaths, EditorPreferences, PrefValue};
use regia_editor::shell::{EditorShell, Panel};

/// One GPU test of this binary at a time: concurrent device create-and-drop in one process
/// live-locks the NVIDIA driver (ADR-1438, ADR-1439).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Window size in points; the capture is this times the scale in pixels.
const WINDOW: [f32; 2] = [1280.0, 800.0];

/// A narrow window, for the toolbar's overflow layout.
const NARROW: [f32; 2] = [900.0, 640.0];

/// One captured view: its file-name tag, the window size in points, the scales to capture it at,
/// and the panel brought forward first.
type View = (&'static str, [f32; 2], &'static [f32], Option<Panel>);

/// The project's asset folders and files, so the content browser has folders and files to list.
const ASSETS: [&str; 8] = [
    "levels/main.level.ron",
    "levels/harbor.level.ron",
    "materials/brick.material.ron",
    "materials/water.material.ron",
    "textures/brick_albedo.png",
    "textures/brick_normal.png",
    "audio/waves.ogg",
    "scripts/door.rhai",
];

/// Log lines of every level, so the Output Log shows its level icons and chips.
const LOG: [(&str, &str, &str); 6] = [
    ("INFO", "regia_editor::project", "Opened project Harbor Run"),
    ("DEBUG", "regia_asset::watch", "Watching 8 asset files"),
    ("INFO", "regia_render::device", "Adapter ready, 3 queues"),
    (
        "WARN",
        "regia_asset::cook",
        "assets/textures/brick_normal.png: no mipmaps, generating them",
    ),
    (
        "ERROR",
        "regia_audio::decode",
        "assets/audio/waves.ogg: unsupported channel layout",
    ),
    (
        "INFO",
        "regia_editor::level_io",
        "Loaded assets/levels/main.level.ron (0 entities)",
    ),
];

fn project(dir: &Path) -> PathBuf {
    let root = dir.join("harbor-run");
    for asset in ASSETS {
        let path = root.join("assets").join(asset);
        std::fs::create_dir_all(path.parent().expect("asset folder")).expect("asset folder");
        let body = if asset.ends_with(".level.ron") {
            "( format_version: 1, entities: [] )"
        } else {
            ""
        };
        std::fs::write(&path, body).expect("asset");
    }
    std::fs::write(
        root.join("Regia.toml"),
        "[project]\nname = \"Harbor Run\"\nid = \"com.example.harbor\"\n",
    )
    .expect("manifest");
    root
}

fn edit_app(root: &Path, config: &Path) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.init_resource::<regia_editor::command::UndoStack>()
        .init_resource::<regia_editor::selection::Selection>()
        .init_resource::<regia_editor::viewport::EditorCamera>()
        .init_resource::<regia_editor::viewport::GizmoState>()
        .init_resource::<regia_editor::viewport::ViewportSettings>();
    let open = regia_editor::level_io::new_level(app.world_mut());
    app.world_mut().insert_resource(open);
    regia_editor::agent_ext::install(app.world_mut());
    app.world_mut().insert_resource(EditorConfigPaths::at(config));
    app.world_mut()
        .insert_resource(regia_editor::agent_ext::EditorProject {
            root: Some(root.to_path_buf()),
        });
    app.update();
    app
}

/// Whether two colors match within the rounding of an sRGB render target.
fn near(a: egui::Color32, b: egui::Color32) -> bool {
    a.r().abs_diff(b.r()) <= 2 && a.g().abs_diff(b.g()) <= 2 && a.b().abs_diff(b.b()) <= 2
}

#[test]
fn editor_chrome_captures_for_review() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = match regia_render::RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no GPU adapter (install Mesa lavapipe or use WARP): {err}"),
    };
    let shots = regia_core::brand::env_var("REGIA_EDITOR_SHOTS")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir().join("regia-editor-shots"));
    std::fs::create_dir_all(&shots).expect("shot dir");
    for (level, target, message) in LOG {
        regia_core::log::ring::push(level, target, message.to_owned());
    }
    let dir = regia_test_utils::unique_temp_dir("chrome-shots");
    let root = project(&dir);
    let themes = [("default", "graphite"), ("paper", "paper")];
    let views: [View; 3] = [
        ("content", WINDOW, &[1.0, 1.5], None),
        ("console", WINDOW, &[1.0, 1.5], Some(Panel::OutputLog)),
        ("narrow", NARROW, &[1.0], None),
    ];
    let mut corners = Vec::new();
    for (choice, label) in themes {
        let (tokens, _) = regia_editor::theme::builtin_editor_theme(choice).expect("built in");
        for (view, window, scales, panel) in views {
            for &scale in scales {
                let config = dir.join(format!("config-{label}-{view}-{scale}"));
                let mut app = edit_app(&root, &config);
                app.world_mut()
                    .get_resource_or_insert_with(EditorPreferences::default)
                    .set("appearance.theme", &PrefValue::Text(choice.to_string()))
                    .expect("a built-in theme choice");
                regia_editor::editor_prefs::apply_appearance(app.world_mut());
                let mut shell = EditorShell::new(Some(device.clone()), Some(root.clone()));
                if let Some(panel) = panel {
                    shell.open_panel(panel);
                }
                let ctx = egui::Context::default();
                let size = [
                    (window[0] * scale).round() as u32,
                    (window[1] * scale).round() as u32,
                ];
                let image = regia_editor::window_capture::capture_editor_window(
                    &mut shell,
                    &ctx,
                    app.world_mut(),
                    &device,
                    size,
                    scale,
                    4,
                )
                .expect("window capture");
                assert_eq!([image.width() as u32, image.height() as u32], size);
                let bytes: Vec<u8> = image
                    .pixels
                    .iter()
                    .flat_map(|p| [p.r(), p.g(), p.b(), p.a()])
                    .collect();
                let percent = (scale * 100.0).round() as u32;
                let path = shots.join(format!("chrome_{view}_{label}_{percent}.png"));
                image::RgbaImage::from_raw(size[0], size[1], bytes)
                    .expect("size")
                    .save(&path)
                    .expect("png");
                eprintln!("{view}, {label}, {percent} %: {}", path.display());
                let area = image.pixels.len() as f32;
                let painted = image
                    .pixels
                    .iter()
                    .filter(|p| {
                        near(**p, tokens.ground)
                            || near(**p, tokens.panel)
                            || near(**p, tokens.raised)
                            || near(**p, tokens.well)
                    })
                    .count() as f32
                    / area;
                assert!(
                    painted > 0.2,
                    "{view} {label}: only {:.1} % of the window is the theme's surfaces",
                    painted * 100.0
                );
                assert!(
                    image.pixels.iter().any(|p| near(*p, tokens.text)),
                    "{view} {label}: no pixel in the text color {:?}",
                    tokens.text
                );
                if view == "content" && scale == 1.0 {
                    // The top-left corner sits in the menu bar, away from the viewport's 3D image.
                    corners.push(image.pixels[(size[0] as usize) * 4 + 4]);
                }
            }
        }
    }
    assert_ne!(corners[0], corners[1], "the two themes paint differently");
    let _ = std::fs::remove_dir_all(&dir);
}

mod chrome_panels {
    //! Offscreen captures of the editor's Outliner, Inspector and dialogs for a person to review
    //! (ADR-16181): an open project whose level holds meshes, lights, a camera and a parented group,
    //! with one entity selected; then the About window, the New level dialog, the Save all
    //! confirmation, the Preferences panel, and the Layers and World Settings panels (whose buttons are
    //! the shared agent-parity action buttons). Each scene is captured in Piercing Graphite and Paper at
    //! 100 % and 150 % UI scale; the PNGs go to `REGIA_EDITOR_SHOTS` (default the temp dir) as
    //! `chrome_<scene>_<theme>_<percent>.png`. Without a golden, the test checks that each capture is
    //! painted in the theme's surface and text colors.

    use std::path::PathBuf;

    use regia_app::prelude::*;
    use regia_core::id::Guid;
    use regia_core::math::Vec3;
    use regia_editor::command::{EditorCommand as _, Reparent, SpawnEntities, UndoStack};
    use regia_editor::editor_prefs::{EditorPreferences, PrefValue};
    use regia_editor::selection::{SelectMode, Selection};
    use regia_editor::shell::{EditorShell, Panel};
    use regia_render::{Camera, DirectionalLight, MeshSource, PointLight, SpotLight};
    use regia_scene::prelude::Transform;

    /// Window size in points; the capture is this times the scale in pixels.
    const WINDOW: [f32; 2] = [1280.0, 800.0];

    /// The scenes captured, by file name part.
    const SCENES: [&str; 7] = [
        "outliner",
        "about",
        "new_level",
        "save_all",
        "preferences",
        "layers",
        "world_settings",
    ];

    fn edit_app() -> App {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(regia_scene::ScenePlugin);
        app.init_resource::<UndoStack>()
            .init_resource::<Selection>()
            .init_resource::<regia_editor::viewport::EditorCamera>()
            .init_resource::<regia_editor::viewport::GizmoState>()
            .init_resource::<regia_editor::viewport::ViewportSettings>();
        let open = regia_editor::level_io::new_level(app.world_mut());
        app.world_mut().insert_resource(open);
        regia_editor::agent_ext::install(app.world_mut());
        app.update();
        app
    }

    fn spawn(app: &mut App, name: &str, at: Vec3) -> Entity {
        let mut command = SpawnEntities::new_entity(
            app.world(),
            Guid::new_random(),
            name,
            Transform::from_translation(at),
        )
        .expect("spawn command");
        command.apply(app.world_mut());
        let world = app.world();
        let entity = world
            .iter_entities()
            .map(|e| e.id())
            .find(|e| regia_editor::outliner::display_name(world, *e) == name)
            .expect("spawned");
        app.world_mut()
            .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
            .push(Box::new(command));
        entity
    }

    fn parent(app: &mut App, child: Entity, parent: Entity) {
        let mut command = Reparent::capture(app.world(), child, Some(parent));
        command.apply(app.world_mut());
        app.world_mut()
            .resource_mut::<UndoStack>()
            .push(Box::new(command));
    }

    /// Fills the open level with a mix of node types: meshes, three light kinds, a camera and a
    /// parented group two levels deep. Returns the entity to select.
    fn populate(app: &mut App) -> Entity {
        let crate_mesh = spawn(app, "Supply Crate", Vec3::new(2.0, 0.5, 0.0));
        app.world_mut()
            .entity_mut(crate_mesh)
            .insert(MeshSource::new(MeshSource::BUILTIN_CUBE, ""));
        let sun = spawn(app, "Sun", Vec3::new(0.0, 8.0, 0.0));
        app.world_mut()
            .entity_mut(sun)
            .insert(DirectionalLight::default());
        let lamp = spawn(app, "Porch Lamp", Vec3::new(3.0, 2.5, 1.5));
        app.world_mut().entity_mut(lamp).insert(PointLight::default());
        let spot = spawn(app, "Gate Spot", Vec3::new(-2.0, 3.0, 0.0));
        app.world_mut().entity_mut(spot).insert(SpotLight::default());
        let cam = spawn(app, "Gate Camera", Vec3::new(0.0, 2.0, 8.0));
        app.world_mut().entity_mut(cam).insert(Camera::default());
        let group = spawn(app, "Watchtower", Vec3::new(-4.0, 0.0, -3.0));
        let base = spawn(app, "Tower Base", Vec3::ZERO);
        app.world_mut()
            .entity_mut(base)
            .insert(MeshSource::new(MeshSource::BUILTIN_CUBE, ""));
        parent(app, base, group);
        let top = spawn(app, "Tower Roof", Vec3::new(0.0, 3.0, 0.0));
        app.world_mut()
            .entity_mut(top)
            .insert(MeshSource::new(MeshSource::BUILTIN_SPHERE, ""));
        parent(app, top, base);
        let beacon = spawn(app, "Beacon Light", Vec3::new(0.0, 1.0, 0.0));
        app.world_mut().entity_mut(beacon).insert(PointLight::default());
        parent(app, beacon, top);
        let barrel = spawn(app, "Barrel", Vec3::new(1.0, 0.5, 2.0));
        app.world_mut()
            .entity_mut(barrel)
            .insert(MeshSource::new(MeshSource::BUILTIN_SPHERE, ""));
        barrel
    }

    /// Whether two colors match within the rounding of an sRGB render target.
    fn near(a: egui::Color32, b: egui::Color32) -> bool {
        a.r().abs_diff(b.r()) <= 2 && a.g().abs_diff(b.g()) <= 2 && a.b().abs_diff(b.b()) <= 2
    }

    /// `color` behind the dialog stack's veil (ADR-16010): black at alpha 96, which the sRGB
    /// target blends in linear light.
    fn under_veil(color: egui::Color32) -> egui::Color32 {
        let left = 1.0 - 96.0 / 255.0;
        let lit = egui::Rgba::from(color);
        egui::Rgba::from_rgb(lit.r() * left, lit.g() * left, lit.b() * left).into()
    }

    #[test]
    fn editor_chrome_captures_for_review() {
        let _gpu = super::SERIAL_GPU
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let device = match regia_render::RenderDevice::headless() {
            Ok(device) => device,
            Err(err) => panic!("no GPU adapter (install Mesa lavapipe or use WARP): {err}"),
        };
        let shots = regia_core::brand::env_var("REGIA_EDITOR_SHOTS")
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir().join("regia-editor-shots"));
        std::fs::create_dir_all(&shots).expect("shot dir");
        let themes = [("default", "graphite"), ("paper", "paper")];
        for scene in SCENES {
            for (choice, label) in themes {
                for scale in [1.0f32, 1.5] {
                    let dir = regia_test_utils::unique_temp_dir(&format!("chrome-{scene}"));
                    regia_editor::project::set_recent_file_for_tests(dir.join("recents.txt"));
                    let mut app = edit_app();
                    regia_editor::project::create_and_open(app.world_mut(), "Chrome Yard", &dir, "blank")
                        .expect("project");
                    let root = app
                        .world()
                        .get_resource::<regia_editor::agent_ext::EditorProject>()
                        .and_then(|p| p.root.clone())
                        .expect("project root");
                    let selected = populate(&mut app);
                    let mut selection = Selection::default();
                    selection.select(selected, SelectMode::Replace);
                    app.world_mut().insert_resource(selection);
                    app.world_mut()
                        .get_resource_or_insert_with(EditorPreferences::default)
                        .set("appearance.theme", &PrefValue::Text(choice.to_string()))
                        .expect("a built-in theme choice");
                    regia_editor::editor_prefs::apply_appearance(app.world_mut());
                    app.update();
                    let mut shell = EditorShell::new(Some(device.clone()), Some(root.clone()));
                    match scene {
                        "about" => regia_editor::about::open_about(app.world_mut()),
                        "new_level" => regia_editor::level_templates::open_dialog(app.world_mut()),
                        "save_all" => regia_editor::save_all_dialog::open_dialog(
                            app.world_mut(),
                            regia_editor::save_all_dialog::SavePurpose::SaveAll,
                        ),
                        "preferences" => shell.open_panel(Panel::Preferences),
                        "layers" => shell.open_panel(Panel::Layers),
                        "world_settings" => shell.open_panel(Panel::WorldSettings),
                        _ => {}
                    }
                    let (tokens, _) = regia_editor::theme::builtin_editor_theme(choice).expect("built in");
                    let ctx = egui::Context::default();
                    let size = [
                        (WINDOW[0] * scale).round() as u32,
                        (WINDOW[1] * scale).round() as u32,
                    ];
                    let image = regia_editor::window_capture::capture_editor_window(
                        &mut shell,
                        &ctx,
                        app.world_mut(),
                        &device,
                        size,
                        scale,
                        4,
                    )
                    .expect("window capture");
                    assert_eq!([image.width() as u32, image.height() as u32], size);
                    let bytes: Vec<u8> = image
                        .pixels
                        .iter()
                        .flat_map(|p| [p.r(), p.g(), p.b(), p.a()])
                        .collect();
                    let percent = (scale * 100.0).round() as u32;
                    let path = shots.join(format!("chrome_{scene}_{label}_{percent}.png"));
                    image::RgbaImage::from_raw(size[0], size[1], bytes)
                        .expect("size")
                        .save(&path)
                        .expect("png");
                    eprintln!("{scene}, {label}, {percent} %: {}", path.display());
                    let area = image.pixels.len() as f32;
                    // Save all is on the dialog stack: the window behind it is dimmed by the veil.
                    let surfaces = [tokens.ground, tokens.panel, tokens.raised].map(|surface| {
                        if scene == "save_all" {
                            under_veil(surface)
                        } else {
                            surface
                        }
                    });
                    let painted = image
                        .pixels
                        .iter()
                        .filter(|p| surfaces.iter().any(|surface| near(**p, *surface)))
                        .count() as f32
                        / area;
                    assert!(
                        painted > 0.2,
                        "{scene} {label}: only {:.1} % of the window is the theme's surfaces",
                        painted * 100.0
                    );
                    assert!(
                        image.pixels.iter().any(|p| near(*p, tokens.text)),
                        "{scene} {label}: no pixel in the text color {:?}",
                        tokens.text
                    );
                    drop(shell);
                    let _ = std::fs::remove_dir_all(&dir);
                }
            }
        }
    }
}
