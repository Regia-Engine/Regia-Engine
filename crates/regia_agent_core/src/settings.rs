// SPDX-License-Identifier: MPL-2.0
//! The agent server's settings and the schedule it answers in.

use std::path::PathBuf;

use regia_app::prelude::*;

/// Agent server configuration.
///
/// # Example
///
/// ```
/// # use regia_agent_core::settings as regia_agent;
/// use regia_agent::AgentSettings;
///
/// let settings = AgentSettings::default();
/// assert!(settings.project_dir.is_none()); // derive the project directory automatically
/// ```
#[derive(Resource, Debug, Clone, Default)]
pub struct AgentSettings {
    /// Project directory for `.regia/agent/` (see `endpoint::resolve_project_dir`).
    pub project_dir: Option<PathBuf>,
}

/// The name of the schedule the agent drains its request inbox in every frame
/// (`dispatch::process_requests`, added to `PreUpdate` in `AgentPlugin`). While the
/// system-access record is still pending, `kinds::describe` names this schedule as `unread`
/// (spec 101 § 6.3) — one constant names it at both sites, and the debug-assert at the dispatch
/// site plus `kinds::tests::dispatch_schedule_name_matches` fail if they ever diverge.
#[doc(hidden)]
pub const AGENT_DISPATCH_SCHEDULE: &str = "PreUpdate";

/// Where this app advertised its endpoint (removed on exit).
#[derive(Resource, Debug, Clone)]
pub struct AgentEndpoint {
    /// The `.regia/agent` directory.
    pub dir: PathBuf,
    /// The WebSocket URL.
    pub url: String,
}

/// Scratch output root for agent artifacts that have no explicit `out_dir` — theme previews,
/// WAV renders. The system temp directory on desktop; on Android the app's internal data
/// directory, because `std::env::temp_dir()` there falls back to `/data/local/tmp`, owned by
/// the shell user, which an app uid cannot create directories in (`ui.theme_preview` and
/// `audio.render_check` would fail on device with `PermissionDenied`).
#[doc(hidden)]
pub fn scratch_out_dir(world: &World, leaf: &str) -> PathBuf {
    scratch_out_dir_from(android_data_dir(world).as_deref(), leaf)
}

/// [`scratch_out_dir`]'s pure choice, split out so the Android shape is testable on any host:
/// an app-private data directory wins; without one, the system temp directory.
fn scratch_out_dir_from(android_data: Option<&std::path::Path>, leaf: &str) -> PathBuf {
    match android_data {
        Some(dir) => dir.join(leaf),
        None => std::env::temp_dir().join(leaf),
    }
}

/// The running activity's app-private internal data path on Android, `None` on other targets
/// and before the platform plugin saw the activity (the temp-dir fallback then stays).
#[cfg(target_os = "android")]
fn android_data_dir(world: &World) -> Option<PathBuf> {
    world
        .get_resource::<regia_platform::AndroidAppHandle>()
        .and_then(|handle| handle.0.internal_data_path())
}

#[cfg(not(target_os = "android"))]
fn android_data_dir(_world: &World) -> Option<PathBuf> {
    None
}

#[cfg(test)]
mod scratch_out_dir_tests {
    use super::{scratch_out_dir, scratch_out_dir_from};
    use std::path::Path;

    /// audit-agent7-platform (M): on Android `std::env::temp_dir()` falls back to the
    /// shell-owned `/data/local/tmp`, which an app uid cannot write; an app-private data dir
    /// must win. The choice is pure so the Android shape is testable on every host.
    #[test]
    fn app_private_data_wins_over_the_system_temp_dir() {
        let dir = scratch_out_dir_from(
            Some(Path::new("/data/user/0/com.example/files")),
            "regia-theme-preview",
        );
        assert_eq!(
            dir,
            Path::new("/data/user/0/com.example/files").join("regia-theme-preview")
        );
        assert!(!dir.starts_with("/data/local/tmp"), "{dir:?}");
    }

    #[test]
    fn without_a_platform_data_dir_the_system_temp_dir_is_used() {
        let dir = scratch_out_dir_from(None, "regia_audio_mix");
        assert_eq!(dir, std::env::temp_dir().join("regia_audio_mix"));
        // Desktop contract: the reply's `path`/`out_dir` stays under the system temp dir.
        let world = regia_app::prelude::World::new();
        assert_eq!(scratch_out_dir(&world, "regia_audio_mix"), dir);
    }
}
