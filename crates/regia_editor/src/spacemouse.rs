// SPDX-License-Identifier: MPL-2.0
//! The editor's SpaceMouse seam. `regia_input::spacemouse` exists on desktop targets only
//! (`cfg(all(feature = "devices", not(target_os = "android")))`), and the Android workspace check
//! compiles the editor, so editor code names these items through this module: on desktop it
//! re-exports the real backend, and Android builds get small no-op stand-ins (ADR-10356). The
//! editor stays desktop-only at run time; the stand-ins only let the crate type-check.
//!
//! A new item the editor uses must be added to both halves: the Android workspace check
//! (`cargo ndk -t arm64-v8a check --workspace`) fails on a name the Android half lacks.

#[cfg(not(target_os = "android"))]
pub use regia_input::spacemouse::{
    GesturePhase, NavContext, NavDelta, ObjectGesture, SpaceMouseAction, SpaceMouseDevices, SpaceMouseNav,
    SpaceMousePlugin, SpaceMouseState, SpaceMouseWaker, actions, nav,
};

#[cfg(target_os = "android")]
mod stub {
    use std::sync::Arc;

    // The glob matters: bevy derive expansions name `bevy_ecs`, which `regia_ecs::prelude`
    // re-exports (the desktop plugin file does the same).
    use regia_app::prelude::*;
    use regia_core::math::{Vec2, Vec3};

    /// Android stub of the real action message.
    #[derive(Debug, Clone, Default, Message)]
    pub struct SpaceMouseAction {
        /// The action name.
        pub action: String,
    }

    /// Android stub of the device registry.
    #[derive(Resource, Debug, Clone, Default)]
    pub struct SpaceMouseDevices;

    impl SpaceMouseDevices {
        /// How many devices are connected.
        #[must_use]
        pub fn connected(&self) -> usize {
            0
        }
    }

    /// The gesture phase of one object-tool pass.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub enum GesturePhase {
        /// No gesture is active.
        #[default]
        Idle,
        /// A gesture began this frame.
        Began,
        /// A gesture is moving.
        Moving,
        /// A gesture ended this frame.
        Ended,
    }

    /// Android stub of one navigation context.
    #[derive(Debug, Clone, Copy, Default)]
    pub struct NavContext;

    impl NavContext {
        /// Orbit context at `distance`.
        #[must_use]
        pub fn orbit(_distance: f32) -> Self {
            Self
        }

        /// Fly context at `scene_scale`.
        #[must_use]
        pub fn fly(_scene_scale: f32) -> Self {
            Self
        }

        /// View2D context over `visible_extent`.
        #[must_use]
        pub fn view2d(_visible_extent: f32) -> Self {
            Self
        }

        /// Timeline context over `visible_span`.
        #[must_use]
        pub fn timeline(_visible_span: f32) -> Self {
            Self
        }

        /// Android stub; keeps `self`.
        #[must_use]
        pub fn with_pitch(self, _pitch: f32) -> Self {
            self
        }

        /// Android stub; keeps `self`.
        #[must_use]
        pub fn with_config<T>(self, _config: &T) -> Self {
            self
        }

        /// Android stub; keeps `self`.
        #[must_use]
        pub fn with_toggles(self, _toggles: &SpaceMouseNav) -> Self {
            self
        }
    }

    /// Android stub of one navigation delta, with the real delta's fields.
    #[derive(Debug, Clone, Copy, PartialEq)]
    pub struct NavDelta {
        /// View-plane translation.
        pub pan: Vec3,
        /// Orbit yaw and pitch.
        pub orbit: Vec2,
        /// Roll delta.
        pub roll: f32,
        /// Zoom multiplier.
        pub zoom: f32,
        /// Fly-mode camera motion.
        pub translate: Vec3,
        /// Timeline playhead motion.
        pub scrub: f32,
        /// Step: -1, 0 or +1.
        pub step: i8,
        /// Step hold time.
        pub step_held: f32,
        /// Step tilt direction.
        pub step_dir: i8,
    }

    impl NavDelta {
        /// The no-op delta.
        pub const IDENTITY: Self = Self {
            pan: Vec3::ZERO,
            orbit: Vec2::ZERO,
            roll: 0.0,
            zoom: 1.0,
            translate: Vec3::ZERO,
            scrub: 0.0,
            step: 0,
            step_held: 0.0,
            step_dir: 0,
        };
    }

    impl Default for NavDelta {
        fn default() -> Self {
            Self::IDENTITY
        }
    }

    /// Android stub of the object-tool gesture tracker. Braced like the real tracker (which holds
    /// state), so `ObjectGesture::default()` reads the same on every target.
    #[derive(Debug, Clone, Copy, Default)]
    pub struct ObjectGesture {}

    impl ObjectGesture {
        /// Whether a gesture is open.
        #[must_use]
        pub fn is_active(&self) -> bool {
            false
        }

        /// Updates the gesture state from one sample.
        #[must_use]
        pub fn update(&mut self, _state: &SpaceMouseState, _dt: f32) -> GesturePhase {
            GesturePhase::Idle
        }
    }

    /// Android stub of the editor toggles.
    #[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct SpaceMouseNav {
        /// Whether the Object tool is on.
        pub object_tool: bool,
    }

    /// Android stub of the live device state.
    #[derive(Resource, Debug, Clone, Copy, Default, PartialEq)]
    pub struct SpaceMouseState;

    impl SpaceMouseState {
        /// Android stub; every axis is at rest.
        #[must_use]
        pub fn axes(&self) -> [f32; 6] {
            [0.0; 6]
        }
    }

    /// Android stub of the event-loop waker.
    #[derive(Resource, Clone)]
    pub struct SpaceMouseWaker(pub Arc<dyn Fn() + Send + Sync>);

    impl SpaceMouseWaker {
        /// Builds a waker from `wake`.
        #[must_use]
        pub fn new<F>(wake: F) -> Self
        where
            F: Fn() + Send + Sync + 'static,
        {
            Self(Arc::new(wake))
        }
    }

    /// Desktop-only action names that the editor still references in Android builds.
    pub mod actions {
        /// Toggle the Object tool.
        pub const OBJECT_TOOL_TOGGLE: &str = "spacemouse.object_tool_toggle";
        /// Frame the selection.
        pub const FIT_SELECTION: &str = "view.fit_selection";
        /// Reset to the home camera.
        pub const HOME: &str = "view.home";
    }

    /// Android stub of the navigation helper module.
    pub mod nav {
        use super::{NavContext, NavDelta, SpaceMouseState};

        /// Android stub; always answers the identity delta.
        #[must_use]
        pub fn step(_state: &SpaceMouseState, _dt: f32, _ctx: NavContext) -> NavDelta {
            NavDelta::IDENTITY
        }
    }

    /// Android stub of the desktop plugin.
    #[derive(Debug, Clone, Copy, Default)]
    pub struct SpaceMousePlugin {}

    impl Plugin for SpaceMousePlugin {
        fn build(&self, _app: &mut App) {}
    }
}

#[cfg(target_os = "android")]
pub use stub::{
    GesturePhase, NavContext, NavDelta, ObjectGesture, SpaceMouseAction, SpaceMouseDevices, SpaceMouseNav,
    SpaceMousePlugin, SpaceMouseState, SpaceMouseWaker, actions, nav,
};

#[cfg(test)]
mod tests {
    use std::path::Path;

    /// The non-test source of `file`: everything before its first `#[cfg(test)]` line, without
    /// comment lines. A file under a `tests` directory or named `tests.rs` is test code.
    fn non_test_lines(path: &Path, text: &str) -> Vec<(usize, String)> {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        if name == "tests.rs" || path.components().any(|c| c.as_os_str() == "tests") {
            return Vec::new();
        }
        text.lines()
            .enumerate()
            .take_while(|(_, line)| line.trim() != "#[cfg(test)]")
            .filter(|(_, line)| !line.trim_start().starts_with("//"))
            .map(|(i, line)| (i + 1, line.to_owned()))
            .collect()
    }

    fn rust_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
            .filter_map(Result::ok)
            .map(|e| e.path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                rust_files(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }

    /// Editor code names the SpaceMouse backend only through this seam (ADR-10356, ADR-10910):
    /// `regia_input::spacemouse` does not exist on Android, so a direct path outside test code
    /// breaks `cargo ndk -t arm64-v8a check --workspace`, which desktop test runs never build.
    /// Test code may name it (the Android check builds no tests).
    #[test]
    fn editor_code_names_the_spacemouse_backend_only_through_the_seam() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        rust_files(&src, &mut files);
        assert!(files.len() > 10, "found the editor sources");
        let mut direct = Vec::new();
        for path in files {
            if path.file_name().is_some_and(|n| n == "spacemouse.rs") && path.parent() == Some(src.as_path())
            {
                continue;
            }
            let text =
                std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
            for (line, code) in non_test_lines(&path, &text) {
                if code.contains("regia_input::spacemouse") {
                    direct.push(format!("{}:{line}: {}", path.display(), code.trim()));
                }
            }
        }
        assert!(
            direct.is_empty(),
            "name these through `crate::spacemouse` (or `regia_editor::spacemouse` in the binary), and add \
             any missing item to its Android stand-ins:\n{}",
            direct.join("\n")
        );
    }
}
