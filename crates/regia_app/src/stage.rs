// SPDX-License-Identifier: MPL-2.0
//! Stages: one process, one event loop and one OS window, several apps in a row (ADR-11184,
//! amending ADR-013).
//!
//! A *stage* is an [`App`] built from data by a stage function (`fn(&str, &mut App)`): a menu, a
//! match, a results screen. A system writes [`RequestStage`]; at the end of that frame the stage
//! driver (the platform runner's `run_stages`, or [`change_stage`] in a custom runner) replaces
//! the app: the world, its schedules and its plugins are dropped and the next stage is built, in
//! the same event loop. What must outlive the stage (the GPU device and queue with their pipeline
//! cache, the window's surface, the audio output, the gamepad context, the agent server) is named
//! in the old world's [`StageCarry`] by the plugins that own it, taken out before the world drops
//! and put into the new world before its plugins build, so those plugins find it and do not open
//! a second one.
//!
//! The order of a change is fixed ([`change_stage`]):
//!
//! 1. the old world's [`StageCarry`] takes every carried item out, in registration order;
//! 2. the old world drops (the driver's drop: the platform runner times it and applies the clean
//!    exit's world-drop deadline), then the old app's plugins;
//! 3. the driver prepares the new world ([`StageHooks::prepare`]: the platform runner spawns the
//!    primary window's new entity) and returns the [`StageRemap`] of old to new entities;
//! 4. every carried item is restored, in the same order, with that remap;
//! 5. [`CurrentStage`] and the request plumbing are installed, the stage function builds the app,
//!    and its plugins finish.
//!
//! ```
//! use regia_app::prelude::*;
//! use regia_app::stage::{CurrentStage, RequestStage, StageCarry, StageHooks, change_stage};
//!
//! #[derive(Resource)]
//! struct Device(u32);
//!
//! fn stage(name: &str, app: &mut App) {
//!     // The device plugin opens a device only when no stage carried one in.
//!     if !app.world().contains_resource::<Device>() {
//!         app.insert_resource(Device(7));
//!     }
//!     app.world_mut().get_resource_or_init::<StageCarry>().resource::<Device>();
//!     if name == "menu" {
//!         app.add_systems(Update, |mut out: MessageWriter<RequestStage>| {
//!             // No loading frame: the change runs at the end of this frame.
//!             out.write(RequestStage::new("match").with_loading_frames(0));
//!         });
//!     }
//! }
//!
//! let mut app = App::new();
//! regia_app::stage::install(&mut app, "menu", 0);
//! stage("menu", &mut app);
//! app.update();
//! let next = regia_app::stage::take_request(app.world_mut()).expect("requested");
//! change_stage(&mut app, &next, &mut stage, StageHooks::default());
//! assert_eq!(app.world().resource::<CurrentStage>().name, "match");
//! assert_eq!(app.world().resource::<Device>().0, 7);
//! ```

use std::collections::HashMap;
use std::time::Duration;

use regia_core::clock::Instant;
use regia_ecs::prelude::*;

use crate::{App, Last};

/// Longest stage name a request may carry, in bytes.
pub const MAX_STAGE_NAME_LEN: usize = 128;

/// Asks the stage driver for the next stage, by name. Read at the end of the frame (`Last`); when
/// several are written in one frame the last one wins.
///
/// The old stage first runs [`RequestStage::loading_frames`] more frames (default
/// [`DEFAULT_LOADING_FRAMES`]) with the request in [`PendingStage`], so it can draw its loading
/// screen; then the change runs at the end of the last of them. The surface is kept, so that last
/// presented frame stays on screen while the next stage builds.
#[derive(Message, Debug, Clone, PartialEq, Eq)]
pub struct RequestStage {
    /// The next stage's name, as the stage function knows it.
    pub stage: String,
    /// Frames the old stage still runs (and presents) after the one that wrote the request.
    pub loading_frames: u32,
}

/// [`RequestStage::loading_frames`] of [`RequestStage::new`]: one frame to draw the loading screen.
pub const DEFAULT_LOADING_FRAMES: u32 = 1;

/// Most [`RequestStage::loading_frames`] a request may ask for (ten seconds at 60 Hz).
pub const MAX_LOADING_FRAMES: u32 = 600;

impl RequestStage {
    /// A request for `stage` with [`DEFAULT_LOADING_FRAMES`].
    pub fn new(stage: impl Into<String>) -> Self {
        Self {
            stage: stage.into(),
            loading_frames: DEFAULT_LOADING_FRAMES,
        }
    }

    /// The same request with `frames` loading frames (at most [`MAX_LOADING_FRAMES`]; 0: the
    /// change runs at the end of the frame that wrote it).
    #[must_use]
    pub fn with_loading_frames(mut self, frames: u32) -> Self {
        self.loading_frames = frames.min(MAX_LOADING_FRAMES);
        self
    }
}

/// The stage this app is: its name and how many stage changes came before it in this process
/// (the first stage is change 0).
#[derive(Resource, Debug, Clone, PartialEq, Eq)]
pub struct CurrentStage {
    /// The stage's name.
    pub name: String,
    /// Stage changes before this stage.
    pub changes: u64,
}

/// What the runner reports about stages (the platform runner writes it into every stage's world
/// while a stage driver runs the app; `stage.current` reads it).
#[derive(Resource, Debug, Clone, Default, PartialEq)]
pub struct StageRunnerStats {
    /// OS windows the runner has created in this process. One for a game that changes stages:
    /// a second one is the bug this module exists to remove.
    pub windows_created: u32,
    /// The primary OS window's id (winit `WindowId` as a number; stable for the process).
    pub window_id: Option<u64>,
    /// Stage changes so far.
    pub changes: u64,
    /// Teardown of the last change (carry + world drop), milliseconds.
    pub last_teardown_ms: f64,
    /// Build of the last change (stage function + plugin finish), milliseconds.
    pub last_build_ms: f64,
    /// Entities the last dropped world had.
    pub last_entities_dropped: usize,
    /// What the last change carried, in order.
    pub last_carried: Vec<String>,
}

/// The stage request waiting for its change ([`take_request`]). While [`PendingStage::next`] is
/// `Some`, the stage is leaving: a game draws its loading screen then.
#[derive(Resource, Debug, Clone, Default, PartialEq, Eq)]
pub struct PendingStage {
    next: Option<String>,
    frames_left: u32,
}

impl PendingStage {
    /// The requested next stage, if a request is waiting.
    #[must_use]
    pub fn next(&self) -> Option<&str> {
        self.next.as_deref()
    }

    /// Loading frames still to run before the change.
    #[must_use]
    pub fn frames_left(&self) -> u32 {
        self.frames_left
    }
}

/// Why a stage name is refused ([`validate_stage_name`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageNameError {
    /// The name is empty.
    Empty,
    /// The name is longer than [`MAX_STAGE_NAME_LEN`] bytes.
    TooLong,
    /// The name has a control character.
    Control,
}

impl std::fmt::Display for StageNameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Empty => "the stage name is empty",
            Self::TooLong => "the stage name is longer than 128 bytes",
            Self::Control => "the stage name has a control character",
        })
    }
}

impl std::error::Error for StageNameError {}

/// Checks a stage name: not empty, at most [`MAX_STAGE_NAME_LEN`] bytes, no control characters.
pub fn validate_stage_name(name: &str) -> Result<(), StageNameError> {
    if name.is_empty() {
        Err(StageNameError::Empty)
    } else if name.len() > MAX_STAGE_NAME_LEN {
        Err(StageNameError::TooLong)
    } else if name.chars().any(char::is_control) {
        Err(StageNameError::Control)
    } else {
        Ok(())
    }
}

/// Installs the stage plumbing on `app`: [`CurrentStage`] (`name`, `changes`), [`PendingStage`],
/// the [`RequestStage`] message and the `Last` system that turns requests into the pending
/// stage. [`change_stage`] calls it on every stage it builds; a driver calls it on the first.
pub fn install(app: &mut App, name: &str, changes: u64) {
    app.insert_resource(CurrentStage {
        name: name.to_owned(),
        changes,
    })
    .init_resource::<PendingStage>()
    .init_resource::<StageCarry>()
    .add_message::<RequestStage>()
    .add_systems(Last, collect_stage_requests);
}

/// `Last`: the frame's last valid [`RequestStage`] becomes the [`PendingStage`]. A request for
/// the stage already pending leaves its loading countdown running, so a request written every
/// frame still changes the stage. An invalid name is logged and dropped.
fn collect_stage_requests(mut requests: MessageReader<RequestStage>, mut pending: ResMut<PendingStage>) {
    for request in requests.read() {
        match validate_stage_name(&request.stage) {
            Ok(()) if pending.next.as_deref() == Some(request.stage.as_str()) => {}
            Ok(()) => {
                *pending = PendingStage {
                    next: Some(request.stage.clone()),
                    frames_left: request.loading_frames.min(MAX_LOADING_FRAMES),
                };
            }
            Err(err) => {
                tracing::warn!(target: "regia_app", "stage request {:?} refused: {err}", request.stage);
            }
        }
    }
}

/// The driver calls this after every frame: the pending request ([`PendingStage`]) when its
/// loading frames have run (it is taken out then), otherwise `None` (one loading frame is counted).
pub fn take_request(world: &mut World) -> Option<String> {
    let mut pending = world.get_resource_mut::<PendingStage>()?;
    pending.next.as_ref()?;
    if pending.frames_left > 0 {
        pending.frames_left -= 1;
        return None;
    }
    pending.next.take()
}

/// Old-to-new entity pairs of a stage change, for carried items that name entities (the primary
/// window's surface, its OS handle).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StageRemap {
    entities: HashMap<Entity, Entity>,
}

impl StageRemap {
    /// Records that `old` (in the dropped world) is `new` (in the next one).
    pub fn insert(&mut self, old: Entity, new: Entity) {
        self.entities.insert(old, new);
    }

    /// The new world's entity for `old`, if the driver remapped it.
    #[must_use]
    pub fn entity(&self, old: Entity) -> Option<Entity> {
        self.entities.get(&old).copied()
    }

    /// No entity is remapped.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entities.is_empty()
    }

    /// The pairs, in no particular order.
    pub fn iter(&self) -> impl Iterator<Item = (Entity, Entity)> + '_ {
        self.entities.iter().map(|(a, b)| (*a, *b))
    }
}

/// Puts a [`Carried`] item into the next world.
type Restore = Box<dyn FnOnce(&mut World, &StageRemap)>;

/// One item taken out of the old world, waiting to be put into the next one ([`StageCarry`]).
pub struct Carried {
    name: &'static str,
    restore: Restore,
}

impl Carried {
    /// An item named `name` that `restore` puts into the next world.
    pub fn new(name: &'static str, restore: impl FnOnce(&mut World, &StageRemap) + 'static) -> Self {
        Self {
            name,
            restore: Box::new(restore),
        }
    }

    /// The item's name (a type name for the [`StageCarry`] shorthands).
    #[must_use]
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Puts the item into `world`.
    pub fn restore(self, world: &mut World, remap: &StageRemap) {
        (self.restore)(world, remap);
    }
}

impl std::fmt::Debug for Carried {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Carried")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

type Taker = Box<dyn Fn(&mut World) -> Option<Carried> + Send + Sync>;

/// What a stage change keeps: each entry takes one item out of the old world ([`Carried`]).
/// Plugins that own a process-lifetime thing (a device, an output stream, a server) register it
/// here in `build` and, in the same `build`, use the carried one when the world already has it.
/// An entry registered twice under one name counts once.
#[derive(Resource, Default)]
pub struct StageCarry {
    entries: Vec<(&'static str, Taker)>,
}

impl std::fmt::Debug for StageCarry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.names()).finish()
    }
}

impl StageCarry {
    /// Carries the resource `R` as it is.
    pub fn resource<R: Resource>(&mut self) -> &mut Self {
        self.custom(std::any::type_name::<R>(), |world| {
            let value = world.remove_resource::<R>()?;
            Some(Carried::new(std::any::type_name::<R>(), move |world, _| {
                world.insert_resource(value);
            }))
        })
    }

    /// Carries the resource `R`, passing it through `fix` with the stage's [`StageRemap`] before
    /// it goes into the next world (a resource keyed by entity re-keys itself there).
    pub fn resource_remapped<R: Resource>(&mut self, fix: fn(&mut R, &StageRemap)) -> &mut Self {
        self.custom(std::any::type_name::<R>(), move |world| {
            let mut value = world.remove_resource::<R>()?;
            Some(Carried::new(std::any::type_name::<R>(), move |world, remap| {
                fix(&mut value, remap);
                world.insert_resource(value);
            }))
        })
    }

    /// Carries the non-send resource `R` (it stays on the event-loop thread).
    pub fn non_send<R: 'static>(&mut self) -> &mut Self {
        self.custom(std::any::type_name::<R>(), |world| {
            let value = world.remove_non_send::<R>()?;
            Some(Carried::new(std::any::type_name::<R>(), move |world, _| {
                world.insert_non_send(value);
            }))
        })
    }

    /// Carries what `take` takes out of the old world; `None` carries nothing this time.
    pub fn custom(
        &mut self,
        name: &'static str,
        take: impl Fn(&mut World) -> Option<Carried> + Send + Sync + 'static,
    ) -> &mut Self {
        if !self.contains(name) {
            self.entries.push((name, Box::new(take)));
        }
        self
    }

    /// An entry of this name is registered.
    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        self.entries.iter().any(|(n, _)| *n == name)
    }

    /// The registered entries' names, in carry order.
    #[must_use]
    pub fn names(&self) -> Vec<&'static str> {
        self.entries.iter().map(|(n, _)| *n).collect()
    }
}

/// Registers the resource `R` in `app`'s [`StageCarry`] (the plugin shorthand).
pub fn carry_resource<R: Resource>(app: &mut App) {
    app.world_mut()
        .get_resource_or_init::<StageCarry>()
        .resource::<R>();
}

/// Takes every item `world`'s [`StageCarry`] names out of it, in registration order. The carry
/// itself is removed too (the next stage's plugins register their own).
pub fn take_carried(world: &mut World) -> Vec<Carried> {
    let Some(carry) = world.remove_resource::<StageCarry>() else {
        return Vec::new();
    };
    carry.entries.iter().filter_map(|(_, take)| take(world)).collect()
}

/// Drops a stage's old world and returns the slow drops it saw, by resource name
/// ([`StageHooks::drop_world`]).
pub type DropWorld<'a> = &'a mut dyn FnMut(World) -> Vec<(String, Duration)>;

/// Prepares a stage's new world and returns the remap ([`StageHooks::prepare`]).
pub type PrepareWorld<'a> = &'a mut dyn FnMut(&mut World) -> StageRemap;

/// Driver hooks of [`change_stage`]; the defaults drop the world plainly and remap nothing.
#[derive(Default)]
pub struct StageHooks<'a> {
    /// Drops the old world (the platform runner times it and applies the world-drop deadline)
    /// and returns the slow drops it saw, by resource name.
    pub drop_world: Option<DropWorld<'a>>,
    /// Prepares the new, empty world before anything is restored into it (the platform runner
    /// spawns the primary window's entity there) and returns the remap.
    pub prepare: Option<PrepareWorld<'a>>,
}

/// What one stage change did ([`change_stage`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StageChangeReport {
    /// The stage that ended.
    pub from: String,
    /// The stage that started.
    pub to: String,
    /// Stage changes so far in this process, this one included.
    pub changes: u64,
    /// What was carried, in order.
    pub carried: Vec<&'static str>,
    /// Entities the old world had when it dropped.
    pub entities_dropped: usize,
    /// Time from the start of the change to the end of the old world's drop.
    pub teardown: Duration,
    /// Time to build and finish the next stage's plugins.
    pub build: Duration,
    /// Slow drops the driver's drop reported.
    pub slow_drops: Vec<(String, Duration)>,
}

/// Replaces `app` with the stage `next`, built by `build` (module docs: the order). `app` is the
/// next stage's app afterwards; its plugins are finished, its first frame has not run.
pub fn change_stage(
    app: &mut App,
    next: &str,
    build: &mut dyn FnMut(&str, &mut App),
    hooks: StageHooks<'_>,
) -> StageChangeReport {
    let _span = tracing::info_span!("stage_change", to = next).entered();
    let start = Instant::now();
    let (from, changes) = app
        .world()
        .get_resource::<CurrentStage>()
        .map_or((String::new(), 0), |s| (s.name.clone(), s.changes));
    let carried = take_carried(app.world_mut());
    let names: Vec<&'static str> = carried.iter().map(Carried::name).collect();
    // The fresh app is assembled only after the old world and plugins are gone (a plugin may
    // hold a port, a lock or a device that the next stage's plugin opens again).
    let mut previous = std::mem::take(app);
    previous.hand_run_cleanup_to(app);
    let mut world = std::mem::take(previous.world_mut());
    let entities_dropped = world.query::<Entity>().iter(&world).count();
    let slow_drops = match hooks.drop_world {
        Some(drop_world) => drop_world(world),
        None => {
            drop(world);
            Vec::new()
        }
    };
    drop(previous);
    let teardown = start.elapsed();
    let built = Instant::now();
    let remap = match hooks.prepare {
        Some(prepare) => prepare(app.world_mut()),
        None => StageRemap::default(),
    };
    for item in carried {
        item.restore(app.world_mut(), &remap);
    }
    let changes = changes + 1;
    install(app, next, changes);
    build(next, app);
    app.finish_plugins();
    let report = StageChangeReport {
        from,
        to: next.to_owned(),
        changes,
        carried: names,
        entities_dropped,
        teardown,
        build: built.elapsed(),
        slow_drops,
    };
    tracing::info!(
        target: "regia_app",
        "stage change {} -> {} (#{}): teardown {:.1} ms ({} entities), build {:.1} ms, carried [{}]",
        report.from,
        report.to,
        report.changes,
        report.teardown.as_secs_f64() * 1e3,
        report.entities_dropped,
        report.build.as_secs_f64() * 1e3,
        report.carried.join(", ")
    );
    report
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::{Time, Update};

    #[derive(Resource)]
    struct Device(Arc<()>);

    #[derive(Resource, Default)]
    struct PerStage(u32);

    #[derive(Resource)]
    struct ByEntity(Entity);

    fn stage(name: &str, app: &mut App) {
        if !app.world().contains_resource::<Device>() {
            app.insert_resource(Device(Arc::new(())));
        }
        carry_resource::<Device>(app);
        app.init_resource::<PerStage>();
        app.add_systems(Update, |mut s: ResMut<PerStage>| s.0 += 1);
        let _ = name;
    }

    #[test]
    fn requests_become_pending_and_the_last_valid_one_wins() {
        let mut app = App::new();
        install(&mut app, "menu", 0);
        app.add_systems(Update, |mut out: MessageWriter<RequestStage>| {
            out.write(RequestStage::new("a"));
            out.write(RequestStage::new("b").with_loading_frames(2));
            out.write(RequestStage::new(""));
            out.write(RequestStage::new("bad\nname"));
        });
        app.update();
        let pending = app.world().resource::<PendingStage>();
        assert_eq!((pending.next(), pending.frames_left()), (Some("b"), 2));
        // Two loading frames run before the change; the request stays visible meanwhile.
        assert_eq!(take_request(app.world_mut()), None);
        assert_eq!(take_request(app.world_mut()), None);
        assert_eq!(app.world().resource::<PendingStage>().next(), Some("b"));
        assert_eq!(take_request(app.world_mut()).as_deref(), Some("b"));
        assert_eq!(take_request(app.world_mut()), None);
        assert_eq!(app.world().resource::<PendingStage>().next(), None);
    }

    /// A system that writes the same request every frame (the `regia::run_stages` example, a
    /// condition that stays true, a held key) re-arms the loading countdown each frame, so the
    /// driver's `take_request` never reaches 0 and the stage never changes.
    #[test]
    fn review_b_a_request_repeated_every_frame_still_changes_the_stage() {
        let mut app = App::new();
        install(&mut app, "menu", 0);
        app.add_systems(Update, |mut out: MessageWriter<RequestStage>| {
            out.write(RequestStage::new("match"));
        });
        let mut taken = None;
        for _ in 0..10 {
            app.update();
            if let Some(next) = take_request(app.world_mut()) {
                taken = Some(next);
                break;
            }
        }
        assert_eq!(taken.as_deref(), Some("match"));
    }

    /// A cleanup that only a later stage registers runs when the run ends, after the app has
    /// dropped; one registered by both stages runs once.
    #[test]
    fn a_later_stage_cleanup_runs_when_the_run_ends() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        fn both() {
            CALLS.fetch_add(1, SeqCst);
        }
        fn later_only() {
            CALLS.fetch_add(10, SeqCst);
        }
        let mut app = App::new();
        install(&mut app, "menu", 0);
        app.on_run_cleanup(both);
        app.set_runner(|mut app| {
            let mut build = |_: &str, app: &mut App| {
                app.on_run_cleanup(later_only);
                app.on_run_cleanup(both);
            };
            change_stage(&mut app, "match", &mut build, StageHooks::default());
            assert_eq!(CALLS.load(SeqCst), 0);
            crate::AppExit::Success
        });
        assert!(matches!(app.run(), crate::AppExit::Success));
        assert_eq!(CALLS.load(SeqCst), 11);
    }

    #[test]
    fn stage_names_are_checked() {
        assert_eq!(validate_stage_name(""), Err(StageNameError::Empty));
        assert_eq!(
            validate_stage_name(&"x".repeat(129)),
            Err(StageNameError::TooLong)
        );
        assert_eq!(validate_stage_name("a\tb"), Err(StageNameError::Control));
        assert_eq!(validate_stage_name("match_2"), Ok(()));
        assert_eq!(validate_stage_name(&"x".repeat(128)), Ok(()));
    }

    #[test]
    fn a_change_carries_named_items_and_drops_the_rest() {
        let mut app = App::new();
        install(&mut app, "menu", 0);
        stage("menu", &mut app);
        app.update();
        app.update();
        let device = Arc::clone(&app.world().resource::<Device>().0);
        assert_eq!(app.world().resource::<PerStage>().0, 2);
        let report = change_stage(&mut app, "match", &mut stage, StageHooks::default());
        assert_eq!(report.from, "menu");
        assert_eq!(report.to, "match");
        assert_eq!(report.changes, 1);
        assert_eq!(report.carried, vec![std::any::type_name::<Device>()]);
        // The same device, a fresh per-stage resource, a fresh frame counter.
        assert!(Arc::ptr_eq(&device, &app.world().resource::<Device>().0));
        assert_eq!(app.world().resource::<PerStage>().0, 0);
        app.update();
        assert_eq!(app.world().resource::<PerStage>().0, 1);
        assert_eq!(app.world().resource::<Time>().frame_count(), 1);
        assert_eq!(
            *app.world().resource::<CurrentStage>(),
            CurrentStage {
                name: "match".into(),
                changes: 1
            }
        );
        // The test's handle and the world's: no copy was made, none was leaked.
        assert_eq!(Arc::strong_count(&device), 2);
    }

    #[test]
    fn the_old_world_drops_before_the_next_stage_builds() {
        static DROPPED: AtomicUsize = AtomicUsize::new(0);
        struct Lock;
        impl Drop for Lock {
            fn drop(&mut self) {
                DROPPED.fetch_add(1, Ordering::SeqCst);
            }
        }
        #[derive(Resource)]
        struct Holder {
            _lock: Lock,
        }
        let mut app = App::new();
        install(&mut app, "a", 0);
        app.insert_resource(Holder { _lock: Lock });
        let mut seen = None;
        let mut build = |_: &str, app: &mut App| {
            seen = Some(DROPPED.load(Ordering::SeqCst));
            app.insert_resource(Holder { _lock: Lock });
        };
        change_stage(&mut app, "b", &mut build, StageHooks::default());
        assert_eq!(seen, Some(1), "the old holder dropped before the build");
    }

    #[test]
    fn remapped_items_follow_the_prepared_entities() {
        let mut app = App::new();
        install(&mut app, "a", 0);
        let old = app.world_mut().spawn_empty().id();
        // Push the old id past the new world's first entity, so the remap is visible.
        let old = {
            app.world_mut().spawn_empty();
            let e = app.world_mut().spawn_empty().id();
            app.world_mut().despawn(old);
            e
        };
        app.insert_resource(ByEntity(old));
        app.world_mut()
            .resource_mut::<StageCarry>()
            .resource_remapped::<ByEntity>(|value, remap| {
                if let Some(new) = remap.entity(value.0) {
                    value.0 = new;
                }
            });
        let mut new_entity = None;
        let mut prepare = |world: &mut World| {
            let e = world.spawn_empty().id();
            new_entity = Some(e);
            let mut remap = StageRemap::default();
            remap.insert(old, e);
            remap
        };
        change_stage(
            &mut app,
            "b",
            &mut |_, _| {},
            StageHooks {
                prepare: Some(&mut prepare),
                ..Default::default()
            },
        );
        let new = new_entity.expect("prepared");
        assert_ne!(new, old);
        assert_eq!(app.world().resource::<ByEntity>().0, new);
    }

    #[test]
    fn a_carry_named_twice_counts_once_and_a_missing_item_is_skipped() {
        let mut carry = StageCarry::default();
        carry
            .resource::<Device>()
            .resource::<Device>()
            .resource::<PerStage>();
        assert_eq!(carry.names().len(), 2);
        let mut world = World::new();
        world.insert_resource(carry);
        world.insert_resource(PerStage(4));
        let carried = take_carried(&mut world);
        assert_eq!(carried.len(), 1);
        assert_eq!(carried[0].name(), std::any::type_name::<PerStage>());
        assert!(!world.contains_resource::<PerStage>());
        assert!(!world.contains_resource::<StageCarry>());
    }

    #[test]
    fn non_send_items_are_carried() {
        struct Pad(u8);
        let mut world = World::new();
        world.insert_non_send(Pad(3));
        let mut carry = StageCarry::default();
        carry.non_send::<Pad>();
        world.insert_resource(carry);
        let carried = take_carried(&mut world);
        let mut next = World::new();
        for item in carried {
            item.restore(&mut next, &StageRemap::default());
        }
        assert_eq!(next.get_non_send::<Pad>().map(|p| p.0), Some(3));
    }
}
