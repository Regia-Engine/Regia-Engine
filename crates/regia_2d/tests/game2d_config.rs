// SPDX-License-Identifier: MPL-2.0
//! The `[game2d]` table of `Regia.toml` seeds `Game2dConfig` and the 2D draw settings at start
//! (`docs/specs/86-2d-toolkit.md` § 15.1, § 15.2); a key of the wrong type logs
//! `game2d_settings_invalid` and keeps its default; a project without the table draws as before.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use regia_2d::render::DrawSettings;
use regia_2d::{Game2dConfig, Game2dProjectRoot, Game2dSource, Sprite2dPlugin, SpritePass, View2d};
use regia_app::prelude::*;

#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Ok(mut bytes) = self.0.lock() {
            bytes.extend_from_slice(buf);
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Runs `f` with warn-and-above output captured on this thread.
fn capture<T>(f: impl FnOnce() -> T) -> (T, String) {
    // A second live dispatcher makes callsite interest a union re-checked per event, so a parallel
    // test that reached the same callsite first with no subscriber cannot cache it as disabled.
    let _union = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let sink = Sink::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .with_writer({
            let sink = sink.clone();
            move || sink.clone()
        })
        .finish();
    let out = tracing::subscriber::with_default(subscriber, f);
    let text = sink
        .0
        .lock()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default();
    (out, text)
}

fn project(tag: &str, manifest: &str) -> PathBuf {
    let root = regia_test_utils::unique_temp_dir(tag);
    std::fs::create_dir_all(&root).expect("project dir");
    std::fs::write(root.join("Regia.toml"), manifest).expect("manifest");
    root
}

fn app_for(root: &Path) -> App {
    let mut app = App::new();
    app.insert_resource(Game2dProjectRoot(root.to_path_buf()));
    app.add_plugins((MinimalPlugins, regia_scene::ScenePlugin, Sprite2dPlugin));
    app
}

fn extracted(app: &mut App) -> DrawSettings {
    app.update();
    let pass = app.world().resource::<SpritePass>().clone();
    let state = pass.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    state.settings.clone()
}

#[test]
fn game2d_config_from_regia_toml() {
    // The table seeds the config and the draw settings.
    let root = project(
        "game2d-config-seed",
        "[project]\nname = 'Demo'\n\n[game2d]\nvirtual_resolution = [480, 270]\npixels_per_unit = 16\n\
         clear_color = [0.08, 0.08, 0.10, 1.0]\nsort_layers = [\"background\", \"world\"]\n",
    );
    let mut app = app_for(&root);
    {
        let config = app.world().resource::<Game2dConfig>();
        assert!(config.present);
        assert_eq!(config.source, Game2dSource::RegiaToml);
        assert_eq!(config.virtual_resolution, Some([480, 270]));
        assert_eq!(config.pixels_per_unit(), 16.0);
        assert!(config.pixel_art(), "derived from virtual_resolution");
        assert_eq!(config.sort_layers(), ["background", "world"]);
    }
    let settings = extracted(&mut app);
    let pixel = settings
        .pixel_perfect
        .expect("virtual_resolution sets pixel_perfect");
    assert_eq!((pixel.virtual_size.x, pixel.virtual_size.y), (480, 270));
    assert!(settings.snap, "pixel art snaps the camera");
    assert_eq!(settings.clear, Some([0.08, 0.08, 0.10, 1.0]));
    assert_eq!(settings.camera.pixels_per_unit, 16.0);
    let _ = std::fs::remove_dir_all(&root);

    // A key of the wrong type logs game2d_settings_invalid with the key and keeps its default.
    let root = project(
        "game2d-config-bad-key",
        "[game2d]\npixels_per_unit = \"sixteen\"\nlighting = true\n",
    );
    let (app, logs) = capture(|| app_for(&root));
    assert!(logs.contains("game2d_settings_invalid"), "logged: {logs}");
    assert!(logs.contains("pixels_per_unit"), "names the key: {logs}");
    let config = app.world().resource::<Game2dConfig>();
    assert_eq!(config.pixels_per_unit(), 1.0, "the bad key keeps its default");
    assert!(config.lighting(), "the other keys still apply");
    let _ = std::fs::remove_dir_all(&root);

    // No table: the config is the default and the draw settings are the base's.
    let root = project("game2d-config-none", "[project]\nname = 'Demo'\n");
    let mut app = app_for(&root);
    assert_eq!(app.world().resource::<Game2dConfig>(), &Game2dConfig::default());
    assert_eq!(app.world().resource::<View2d>(), &View2d::default());
    let settings = extracted(&mut app);
    let base = View2d::default();
    assert_eq!(settings.pixel_perfect, base.pixel_perfect);
    assert_eq!(settings.snap, base.snap);
    assert_eq!(settings.clear, base.clear);
    assert_eq!(settings.camera, base.camera);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn game2d_config_replaced_by_code_reports_code() {
    let root = project("game2d-config-code", "[game2d]\npixels_per_unit = 8\n");
    let mut app = app_for(&root);
    app.update();
    assert_eq!(
        app.world().resource::<Game2dConfig>().source,
        Game2dSource::RegiaToml
    );
    app.world_mut().resource_mut::<Game2dConfig>().lighting = true;
    app.update();
    let config = app.world().resource::<Game2dConfig>();
    assert_eq!(config.source, Game2dSource::Code);
    assert!(config.lighting());
    let _ = std::fs::remove_dir_all(&root);
}
