// SPDX-License-Identifier: MPL-2.0
//! Stage changes inside the platform runner (ADR-11184, amending ADR-013): one event loop, one
//! OS window, one surface and one GPU device for the whole process, while each stage's world,
//! schedules and plugins are dropped and rebuilt ([`regia_app::stage`]).
//!
//! The host hands the runner a [`StageDriver`] (non-send resource of the first stage's app,
//! `regia::run_stages` does it). After every frame the runner takes the pending
//! [`regia_app::stage::RequestStage`]; when there is one it changes the stage at once: the old
//! world drops with the clean exit's world-drop deadline ([`crate::CleanExitSettings`]), the new
//! world gets the primary window's entity (same OS window, same `WindowId`), the carried items
//! (the window handles, the surface, the device, the audio output, the gamepad context, the
//! agent server), then the stage function builds it. The runner then replays the boot's
//! `Started` + `Resumed` on the new world, so its plugins start exactly as they do at launch
//! (the renderer finds its device and surface and creates neither), and draws the next frame
//! without waiting for a redraw. The old stage's last frame (its loading screen, drawn during the
//! request's loading frames) stays on screen meanwhile: the surface is never dropped.

use std::time::Duration;

use regia_app::prelude::*;
use regia_app::stage::{StageCarry, StageRemap};

use crate::window_os::{DisplayHandle, WindowHandles};

/// A stage function: builds the app of the stage named by its first argument (the engine's
/// plugins, the game's plugins for that stage, its resources).
pub type StageFn = Box<dyn FnMut(&str, &mut App)>;

/// Hands the platform runner the stage function (non-send resource of the first stage's app;
/// the runner takes it out before the first frame). Without it the runner takes no stage request
/// and a [`regia_app::stage::RequestStage`] changes nothing.
pub struct StageDriver {
    build: StageFn,
}

impl StageDriver {
    /// A driver that builds every later stage with `build`.
    pub fn new(build: impl FnMut(&str, &mut App) + 'static) -> Self {
        Self {
            build: Box::new(build),
        }
    }

    /// Builds the stage `name` into `app` (what the runner does at a change).
    pub fn build(&mut self, name: &str, app: &mut App) {
        (self.build)(name, app);
    }
}

impl std::fmt::Debug for StageDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StageDriver").finish_non_exhaustive()
    }
}

/// Marks a primary window that a stage change carried into this world (ADR-11184). The runner
/// also carries its last-applied OS state, so the window layer applies build and Startup edits
/// without reapplying an unchanged mode or cursor grab (ADR-11289).
#[derive(Component, Debug, Clone, Copy, Default)]
pub struct KeptWindow;

/// What the runner reports about stages (`regia_app::stage::StageRunnerStats`, re-exported).
pub use regia_app::stage::StageRunnerStats;

/// Registers the platform's carried items in `app`'s [`StageCarry`]: the OS window handles
/// (re-keyed to the new window entity; any other window closes), the display handle and, with
/// the screen reader, its bridge and OS adapter. Android keeps its activity handle.
pub(crate) fn register_carry(app: &mut App) {
    let mut carry = app.world_mut().get_resource_or_init::<StageCarry>();
    carry.resource_remapped::<WindowHandles>(remap_window_handles);
    carry.resource::<DisplayHandle>();
    carry.resource::<StageRunnerStats>();
    #[cfg(target_os = "android")]
    carry.resource::<crate::AndroidAppHandle>();
    #[cfg(feature = "accesskit")]
    crate::accessibility::register_stage_carry(&mut carry);
}

/// Re-keys the OS window handles to the new world's entities; a window the driver did not remap
/// (a second window of the old stage) is dropped, which closes it.
pub(crate) fn remap_window_handles(handles: &mut WindowHandles, remap: &StageRemap) {
    let old = std::mem::take(handles);
    for (entity, window) in old.iter() {
        if let Some(new) = remap.entity(entity) {
            handles.insert(new, window.clone());
        }
    }
}

/// Drops a stage's world as the clean exit does (each resource timed and watched, ADR-10973),
/// with [`crate::CleanExitSettings::world_drop_deadline`] ending the process when the teardown
/// passes it: a world that cannot finish dropping leaves the event loop thread stuck, so no next
/// stage could run either.
pub(crate) fn drop_stage_world(world: World, settings: &crate::CleanExitSettings) -> Vec<(String, Duration)> {
    drop_stage_world_with_reclaim(world, settings, crate::platform::reclaim_stage_memory)
}

/// The allocator thresholds a stage runner pins (ADR-11415): with glibc's default dynamic
/// thresholds, freeing one large block raises the trim threshold of every thread arena (up to
/// 64 MiB), so each stage change leaves freed pages at the arenas' tops resident.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StageAllocatorPolicy {
    /// Free bytes at an arena's top above which glibc returns them to the OS.
    pub(crate) trim_threshold: usize,
    /// Allocations at or above this size get their own mapping, unmapped when freed.
    pub(crate) mmap_threshold: usize,
}

impl StageAllocatorPolicy {
    /// glibc's own initial values (128 KiB each), held fixed instead of growing.
    pub(crate) const STAGE: Self = Self {
        trim_threshold: 128 << 10,
        mmap_threshold: 128 << 10,
    };
}

/// `true` when the environment already tunes glibc's allocator (a `MALLOC_*` variable or a
/// `glibc.malloc.*` entry in `GLIBC_TUNABLES`); the host's tuning then wins.
pub(crate) fn allocator_tuned_by_environment(
    vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> bool {
    vars.into_iter().any(|(key, value)| {
        let key = key.to_string_lossy();
        key.starts_with("MALLOC_")
            || (key == "GLIBC_TUNABLES" && value.to_string_lossy().contains("glibc.malloc."))
    })
}

/// Pins glibc's trim and mmap thresholds to its initial 128 KiB for a process that changes
/// stages (ADR-11415), unless the environment already tunes the allocator (a `MALLOC_*` variable
/// or a `glibc.malloc.*` entry in `GLIBC_TUNABLES`). Returns `true` when the thresholds were
/// pinned; always `false` on targets without glibc. Calling it again changes nothing.
///
/// `regia::run_stages` calls it first, before the app is built, because the earlier the
/// thresholds are fixed the less of the heap is laid out under glibc's growing thresholds; the
/// platform runner calls it again when it starts with a stage driver. A host that installs
/// [`StageDriver`] itself can call it at the top of `main`.
pub fn configure_stage_allocator() -> bool {
    let policy = StageAllocatorPolicy::STAGE;
    let applied =
        !allocator_tuned_by_environment(std::env::vars_os()) && crate::platform::pin_stage_allocator(policy);
    tracing::debug!(
        target: "regia_platform",
        applied,
        trim_threshold = policy.trim_threshold,
        mmap_threshold = policy.mmap_threshold,
        "stage allocator thresholds"
    );
    applied
}

fn drop_stage_world_with_reclaim(
    world: World,
    settings: &crate::CleanExitSettings,
    reclaim: impl FnOnce(),
) -> Vec<(String, Duration)> {
    let drops = crate::exit::drop_world_with_deadline(world, settings);
    reclaim();
    drops
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_memory_is_reclaimed_after_resource_destructors() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        #[derive(Resource)]
        struct Departing(Arc<AtomicBool>);
        impl Drop for Departing {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(AtomicBool::new(false));
        let mut world = World::new();
        world.insert_resource(Departing(Arc::clone(&dropped)));
        let mut reclaimed = false;
        let _drops = drop_stage_world_with_reclaim(world, &crate::CleanExitSettings::default(), || {
            assert!(
                dropped.load(Ordering::SeqCst),
                "stage allocations must be freed first"
            );
            reclaimed = true;
        });
        assert!(reclaimed, "the completed drop runs reclamation");
    }

    #[test]
    fn a_driver_builds_with_its_function() {
        let mut driver = StageDriver::new(|name, app| {
            app.insert_resource(StageRunnerStats {
                last_carried: vec![name.to_owned()],
                ..Default::default()
            });
        });
        let mut app = App::new();
        driver.build("results", &mut app);
        assert_eq!(
            app.world().resource::<StageRunnerStats>().last_carried,
            vec!["results".to_owned()]
        );
    }

    #[test]
    fn the_platform_carry_names_its_items() {
        let mut app = App::new();
        register_carry(&mut app);
        let names = app.world().resource::<StageCarry>().names();
        assert!(names.contains(&std::any::type_name::<StageRunnerStats>()));
        assert!(names.contains(&std::any::type_name::<WindowHandles>()));
    }

    fn vars(pairs: &[(&str, &str)]) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
        pairs.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect()
    }

    #[test]
    fn host_allocator_tuning_wins_over_the_stage_policy() {
        assert!(allocator_tuned_by_environment(vars(&[("MALLOC_ARENA_MAX", "2")])));
        assert!(allocator_tuned_by_environment(vars(&[(
            "MALLOC_TRIM_THRESHOLD_",
            "0"
        )])));
        assert!(allocator_tuned_by_environment(vars(&[(
            "GLIBC_TUNABLES",
            "glibc.pthread.rseq=0:glibc.malloc.mmap_threshold=65536"
        )])));
        assert!(!allocator_tuned_by_environment(vars(&[(
            "GLIBC_TUNABLES",
            "glibc.pthread.rseq=0"
        )])));
        assert!(!allocator_tuned_by_environment(vars(&[
            ("PATH", "/usr/bin"),
            ("HOME", "/root")
        ])));
    }

    #[test]
    fn the_stage_policy_holds_glibcs_initial_thresholds() {
        let policy = StageAllocatorPolicy::STAGE;
        assert_eq!(policy.trim_threshold, 128 << 10);
        assert_eq!(policy.mmap_threshold, 128 << 10);
        // glibc accepts both (its thresholds stay fixed from here); other allocators keep theirs.
        let applied = crate::platform::pin_stage_allocator(policy);
        assert_eq!(applied, cfg!(all(target_os = "linux", target_env = "gnu")));
    }
}
