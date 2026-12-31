// SPDX-License-Identifier: MPL-2.0
//! `[render] low_memory_step_down` in `Regia.toml` (spec 146 § 8, ADR-16401).
//!
//! ```toml
//! [render]
//! low_memory_step_down = false
//! ```
//!
//! The key is optional and defaults to off. A `true` key turns
//! [`regia_render::quality::LowMemoryStepDown`] on. A `false` key, or a missing key, leaves a
//! value the game set in code. The renderer counts `LowMemory` either way; only the flag
//! changes the tier. A bad table is a warning, not a failed start. A packaged game has no
//! manifest and reads the key from the package's `build_info.json`.

use std::path::{Path, PathBuf};

use regia_app::prelude::*;
use regia_render::quality::LowMemoryStepDown;
use serde::Deserialize;

#[derive(Debug, Clone, Default, Deserialize)]
struct RenderTable {
    #[serde(default)]
    low_memory_step_down: bool,
}

#[derive(Debug, Default, Deserialize)]
struct Manifest {
    #[serde(default)]
    render: RenderTable,
}

/// Parses `[render] low_memory_step_down`. An absent table is `false`. A value of the wrong type
/// is an error naming the table.
pub fn step_down_from_manifest(text: &str) -> Result<bool, String> {
    toml::from_str::<Manifest>(text)
        .map(|manifest| manifest.render.low_memory_step_down)
        .map_err(|error| format!("{} [render]: {error}", regia_core::brand::MANIFEST_FILE))
}

/// Reads the flag from the project manifest under `root`. A missing manifest is `false`.
pub fn load_step_down(root: &Path) -> Result<bool, String> {
    let Some(path) = regia_core::brand::project_manifest(root) else {
        return Ok(false);
    };
    let text = std::fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    step_down_from_manifest(&text)
}

/// Applies `enabled`. `false` does not replace a flag already stored.
pub fn apply_step_down(enabled: bool, world: &mut World) {
    if enabled || !world.contains_resource::<LowMemoryStepDown>() {
        world.insert_resource(LowMemoryStepDown(enabled));
    }
}

/// The directory whose manifest supplies the step-down flag.
///
/// `preferred` wins when it contains a project manifest. On Android that directory is the
/// app's internal files directory: the process working directory is not a project directory,
/// and the asset server already treats the files directory as the project root.
pub(crate) fn manifest_root(detected: &Path, preferred: Option<&Path>) -> PathBuf {
    if let Some(root) = preferred
        && regia_core::brand::project_manifest(root).is_some()
    {
        return root.to_path_buf();
    }
    detected.to_path_buf()
}

/// Reads `[render] low_memory_step_down` once, when the plugin is built.
#[derive(Debug, Clone, Default)]
pub struct MobileRamPlugin {
    /// Project root. `None` detects it, then prefers an Android files directory that holds a manifest.
    pub project_root: Option<PathBuf>,
    /// Use this flag instead of the manifest. `None` reads the file.
    pub enabled: Option<bool>,
}

impl Plugin for MobileRamPlugin {
    fn build(&self, app: &mut App) {
        let enabled = match self.enabled {
            Some(enabled) => enabled,
            None => {
                let detected = self
                    .project_root
                    .clone()
                    .unwrap_or_else(regia_asset::detect_project_root);
                // An explicit root is the caller's choice. The files directory applies only
                // when the root was detected.
                let preferred = if self.project_root.is_none() {
                    android_files_root(app)
                } else {
                    None
                };
                let root = manifest_root(&detected, preferred.as_deref());
                let read = if regia_core::brand::project_manifest(&root).is_some() {
                    load_step_down(&root)
                } else {
                    // A packaged game: `regia package` copied the key into `build_info.json`.
                    crate::packaged_config::ensure_loaded(app.world_mut());
                    app.world()
                        .resource::<crate::packaged_config::PackagedConfig>()
                        .low_memory_step_down()
                        .map(Option::unwrap_or_default)
                        .map_err(str::to_string)
                };
                read.unwrap_or_else(|error| {
                    tracing::warn!(target: "regia_framework", "{error}");
                    false
                })
            }
        };
        apply_step_down(enabled, app.world_mut());
    }
}

/// The app-private files directory on Android, where a pushed `Regia.toml` is the project root.
fn android_files_root(app: &App) -> Option<PathBuf> {
    #[cfg(target_os = "android")]
    {
        app.world()
            .get_resource::<regia_platform::AndroidAppHandle>()
            .and_then(|handle| handle.0.internal_data_path())
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_parses_and_unknown_keys_are_ignored() {
        assert!(!step_down_from_manifest("[project]\nname = \"demo\"\n").expect("manifest"));
        assert!(!step_down_from_manifest("[render]\nlow_memory_step_down = false\n").expect("false"));
        assert!(step_down_from_manifest("[render]\nlow_memory_step_down = true\nother = 1\n").expect("true"));
        assert!(step_down_from_manifest("not toml").is_err());
    }

    #[test]
    fn a_false_key_keeps_a_value_set_in_code() {
        let mut world = World::new();
        world.insert_resource(LowMemoryStepDown(true));
        apply_step_down(false, &mut world);
        assert!(world.resource::<LowMemoryStepDown>().0);
        let mut fresh = World::new();
        apply_step_down(false, &mut fresh);
        assert!(!fresh.resource::<LowMemoryStepDown>().0);
        apply_step_down(true, &mut fresh);
        assert!(fresh.resource::<LowMemoryStepDown>().0);
    }

    #[test]
    fn a_manifest_in_the_preferred_directory_wins() {
        let detected = regia_test_utils::unique_temp_dir("mobile-ram-detected");
        let preferred = regia_test_utils::unique_temp_dir("mobile-ram-preferred");
        let file = regia_core::brand::MANIFEST_FILE;
        std::fs::write(detected.join(file), "[render]\nlow_memory_step_down = false\n").expect("detected");
        std::fs::write(preferred.join(file), "[render]\nlow_memory_step_down = true\n").expect("preferred");
        let root = manifest_root(&detected, Some(&preferred));
        assert!(load_step_down(&root).expect("preferred manifest"));
    }

    #[test]
    fn a_preferred_directory_without_a_manifest_keeps_the_detected_root() {
        let detected = regia_test_utils::unique_temp_dir("mobile-ram-detected-only");
        let preferred = regia_test_utils::unique_temp_dir("mobile-ram-empty");
        std::fs::write(
            detected.join(regia_core::brand::MANIFEST_FILE),
            "[render]\nlow_memory_step_down = false\n",
        )
        .expect("detected");
        let root = manifest_root(&detected, Some(&preferred));
        assert!(!load_step_down(&root).expect("detected manifest"));
        assert_eq!(manifest_root(&detected, None), detected);
    }

    #[test]
    fn a_packaged_game_reads_the_key_from_build_info() {
        for (info, expected) in [
            (r#"{"render":{"low_memory_step_down":true}}"#, true),
            ("{}", false),
        ] {
            let root = regia_test_utils::unique_temp_dir("mobile-ram-packaged");
            std::fs::write(root.join("build_info.json"), info).expect("build info");
            let mut app = App::new();
            app.insert_resource(crate::packaged_config::PackagedConfig::read_directory(&root));
            app.add_plugins(MobileRamPlugin {
                project_root: Some(root.clone()),
                enabled: None,
            });
            assert_eq!(app.world().resource::<LowMemoryStepDown>().0, expected, "{info}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn the_plugin_reads_a_project_manifest() {
        let root = regia_test_utils::unique_temp_dir("mobile-ram-step");
        let path = root.join(regia_core::brand::MANIFEST_FILE);
        std::fs::write(&path, "[render]\nlow_memory_step_down = true\n").expect("manifest");
        let mut app = App::new();
        app.add_plugins(MobileRamPlugin {
            project_root: Some(root),
            enabled: None,
        });
        assert!(app.world().resource::<LowMemoryStepDown>().0);
    }
}
