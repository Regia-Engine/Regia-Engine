// SPDX-License-Identifier: MPL-2.0
//! Offscreen captures of the project browser (the editor window with no project open) for a person
//! to review: no, three and forty recent projects, in Piercing Graphite and Paper, at 100 % and
//! 150 % UI scale (ADR-16115). The PNGs go to `REGIA_EDITOR_SHOTS` (default the temp dir) as
//! `project_browser_<count>_<theme>_<percent>.png`. Without a golden, the test checks that each
//! capture is painted in the theme's ground and text colors and that the two themes differ.

use std::path::{Path, PathBuf};

use regia_app::prelude::*;
use regia_editor::editor_prefs::{EditorPreferences, PrefValue};
use regia_editor::shell::EditorShell;

/// One GPU test of this binary at a time: concurrent device create-and-drop in one process
/// live-locks the NVIDIA driver (ADR-1438, ADR-1439).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Window size in points; the capture is this times the scale in pixels.
const WINDOW: [f32; 2] = [1280.0, 800.0];

/// Names for the short list, newest first.
const SHORT: [&str; 3] = ["Harbor Run", "Forest Walk", "Desert Outpost"];

/// A fixed "now" for the sidecar dates, so the captions do not change between runs.
const NOW: u64 = 1_765_900_000;

fn browser_app() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    regia_editor::agent_ext::install(app.world_mut());
    app.update();
    app
}

/// The folder name for a project name: lowercase, spaces as dashes.
fn folder(name: &str) -> String {
    name.to_lowercase().replace(' ', "-")
}

/// Writes `count` projects under `dir`, lists them (newest first) and writes the sidecar with
/// dates, engine versions, a few tags and one pin. In the long list one folder is deleted, so it
/// shows as missing.
fn seed(dir: &Path, count: usize) {
    let names: Vec<String> = if count <= SHORT.len() {
        SHORT.iter().take(count).map(|s| (*s).to_owned()).collect()
    } else {
        (0..count).map(|i| format!("Level Study {:02}", i + 1)).collect()
    };
    let shelf = dir.join("Games");
    let roots: Vec<PathBuf> = names
        .iter()
        .map(|name| {
            let root = shelf.join(folder(name));
            std::fs::create_dir_all(&root).expect("project folder");
            std::fs::write(root.join("Regia.toml"), format!("[project]\nname = \"{name}\"\n"))
                .expect("manifest");
            root
        })
        .collect();
    let recent = regia_editor::project::recent_file().expect("the recent list file");
    std::fs::create_dir_all(recent.parent().expect("config dir")).expect("config dir");
    let body: String = roots.iter().map(|root| format!("{}\n", root.display())).collect();
    std::fs::write(&recent, body).expect("recent list");
    let mut meta = String::from("(\n    version: 1,\n    projects: {\n");
    for (i, root) in roots.iter().enumerate() {
        let tags = match i % 4 {
            0 => "\"demo\"",
            1 => "\"mobile\", \"prototype\"",
            _ => "",
        };
        let version = if i % 3 == 2 { "0.9.1" } else { "0.9.2" };
        let pinned = if i == 1 { ", pinned: true" } else { "" };
        meta.push_str(&format!(
            "        \"{}\": (tags: [{tags}], last_opened: {}, engine_version: \"{version}\"{pinned}),\n",
            root.display(),
            NOW - i as u64 * 86_400,
        ));
    }
    meta.push_str("    },\n)\n");
    std::fs::write(recent.with_file_name("recent_projects_meta.ron"), meta).expect("sidecar");
    if count > SHORT.len() {
        std::fs::remove_dir_all(&roots[4]).expect("remove one project folder");
    }
}

/// Whether two colors match within the rounding of an sRGB render target.
fn near(a: egui::Color32, b: egui::Color32) -> bool {
    a.r().abs_diff(b.r()) <= 2 && a.g().abs_diff(b.g()) <= 2 && a.b().abs_diff(b.b()) <= 2
}

#[test]
fn project_browser_captures_for_review() {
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
    let themes = [("default", "graphite"), ("paper", "paper")];
    for count in [0usize, 3, 40] {
        let dir = regia_test_utils::unique_temp_dir(&format!("pb-shots-{count}"));
        regia_editor::project::set_recent_file_for_tests(dir.join("config/recent_projects.txt"));
        seed(&dir, count);
        let mut grounds = Vec::new();
        for (choice, label) in themes {
            for scale in [1.0f32, 1.5] {
                let mut app = browser_app();
                app.world_mut()
                    .get_resource_or_insert_with(EditorPreferences::default)
                    .set("appearance.theme", &PrefValue::Text(choice.to_string()))
                    .expect("a built-in theme choice");
                regia_editor::editor_prefs::apply_appearance(app.world_mut());
                let (tokens, _) = regia_editor::theme::builtin_editor_theme(choice).expect("built in");
                let mut shell = EditorShell::new(Some(device.clone()), None);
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
                let path = shots.join(format!("project_browser_{count}_{label}_{percent}.png"));
                image::RgbaImage::from_raw(size[0], size[1], bytes)
                    .expect("size")
                    .save(&path)
                    .expect("png");
                eprintln!("{count} projects, {label}, {percent} %: {}", path.display());
                let area = image.pixels.len() as f32;
                let painted = image
                    .pixels
                    .iter()
                    .filter(|p| {
                        near(**p, tokens.ground) || near(**p, tokens.panel) || near(**p, tokens.raised)
                    })
                    .count() as f32
                    / area;
                assert!(
                    painted > 0.3,
                    "{label}: only {:.1} % of the window is the theme's surfaces",
                    painted * 100.0
                );
                assert!(
                    image.pixels.iter().any(|p| near(*p, tokens.text)),
                    "{label}: no pixel in the text color {:?}",
                    tokens.text
                );
                if scale == 1.0 {
                    grounds.push(image.pixels[image.pixels.len() / 2]);
                }
            }
        }
        assert_ne!(grounds[0], grounds[1], "the two themes paint differently");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
