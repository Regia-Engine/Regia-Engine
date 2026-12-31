// SPDX-License-Identifier: MPL-2.0
//! The OS accessibility settings the engine follows while it runs: high contrast, text size and
//! reduced motion (`specs/18-runtime-ui.md` § 6, ADR-16831).
//!
//! [`OsAccessibility`] holds what the OS last reported and, for tests and agents, a simulated value
//! that wins until it is cleared. [`report_os_accessibility`] and [`simulate_os_accessibility`]
//! change it; both write [`OsAccessibilityChanged`] when the current value changes, and keep
//! [`SystemTextScale`] in step. The runner feeds it from [`OsAccessibilityWatcher`] on desktop and
//! from the activity on Android. A headless app never asks the OS.

use regia_app::prelude::*;

use crate::services::SystemTextScale;

/// The smallest OS text size multiplier taken as real; anything below counts as "not reported".
pub const MIN_OS_TEXT_SCALE: f32 = 0.25;
/// The largest OS text size multiplier taken as real; anything above counts as "not reported".
pub const MAX_OS_TEXT_SCALE: f32 = 10.0;

/// What an OS says about its accessibility settings. `None` in a field means the platform has no
/// such setting or it could not be read, and changes nothing.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct OsAccessibilitySettings {
    /// The user asked for stronger contrast.
    pub high_contrast: Option<bool>,
    /// The text size multiplier, 1 = the OS default.
    pub text_scale: Option<f32>,
    /// The user asked for less movement on screen.
    pub reduced_motion: Option<bool>,
}

impl OsAccessibilitySettings {
    /// These settings with an unusable text size (not finite, or outside
    /// [`MIN_OS_TEXT_SCALE`]..=[`MAX_OS_TEXT_SCALE`]) read as "not reported".
    #[must_use]
    pub fn sanitized(self) -> Self {
        Self {
            text_scale: self
                .text_scale
                .filter(|scale| (MIN_OS_TEXT_SCALE..=MAX_OS_TEXT_SCALE).contains(scale)),
            ..self
        }
    }

    /// The text size multiplier to apply: 1 when the OS reports none.
    #[must_use]
    pub fn text_factor(&self) -> f32 {
        self.text_scale.unwrap_or(1.0)
    }

    /// Whether the OS asks for high contrast.
    #[must_use]
    pub fn wants_high_contrast(&self) -> bool {
        self.high_contrast == Some(true)
    }

    /// Whether the OS asks for reduced motion.
    #[must_use]
    pub fn wants_reduced_motion(&self) -> bool {
        self.reduced_motion == Some(true)
    }
}

/// The OS accessibility settings as the app sees them. Read [`Self::current`].
#[derive(Resource, Debug, Clone, Copy, PartialEq, Default)]
pub struct OsAccessibility {
    reported: OsAccessibilitySettings,
    simulated: Option<OsAccessibilitySettings>,
}

impl OsAccessibility {
    /// The settings in force: the simulated ones while there are any, else what the OS reported.
    #[must_use]
    pub fn current(&self) -> OsAccessibilitySettings {
        self.simulated.unwrap_or(self.reported)
    }

    /// What the OS itself last reported.
    #[must_use]
    pub fn reported(&self) -> OsAccessibilitySettings {
        self.reported
    }

    /// The simulated settings, when a test or an agent set some.
    #[must_use]
    pub fn simulated(&self) -> Option<OsAccessibilitySettings> {
        self.simulated
    }

    /// Stores what the OS reports. Returns whether [`Self::current`] changed.
    pub fn report(&mut self, settings: OsAccessibilitySettings) -> bool {
        let before = self.current();
        self.reported = settings.sanitized();
        self.current() != before
    }

    /// Simulates OS settings (`Some`) or goes back to the reported ones (`None`). Returns whether
    /// [`Self::current`] changed.
    pub fn simulate(&mut self, settings: Option<OsAccessibilitySettings>) -> bool {
        let before = self.current();
        self.simulated = settings.map(OsAccessibilitySettings::sanitized);
        self.current() != before
    }
}

/// The OS accessibility settings changed while the app runs (or were read for the first time and
/// differ from "nothing reported"). Read [`OsAccessibility::current`] for later frames.
#[derive(Message, Debug, Clone, Copy, PartialEq)]
pub struct OsAccessibilityChanged {
    /// The settings in force from now on.
    pub settings: OsAccessibilitySettings,
}

/// Stores what the OS reports in [`OsAccessibility`]. A change is visible to every system of the
/// next schedule run, so one reported before a frame applies in that frame.
pub fn report_os_accessibility(world: &mut World, settings: OsAccessibilitySettings) -> bool {
    apply(
        world,
        settings.sanitized(),
        |os| os.reported,
        OsAccessibility::report,
    )
}

/// Simulates OS accessibility settings, or clears the simulation with `None`. Everything that
/// follows the OS reacts as it would to a real change.
pub fn simulate_os_accessibility(world: &mut World, settings: Option<OsAccessibilitySettings>) -> bool {
    let settings = settings.map(OsAccessibilitySettings::sanitized);
    apply(world, settings, |os| os.simulated, OsAccessibility::simulate)
}

/// Runs `change` with `next` unless `now` already returns it, so an unchanged report leaves no
/// change mark; then publishes a changed current value.
fn apply<T: PartialEq>(
    world: &mut World,
    next: T,
    now: impl Fn(&OsAccessibility) -> T,
    change: impl FnOnce(&mut OsAccessibility, T) -> bool,
) -> bool {
    if now(world
        .get_resource_or_insert_with(OsAccessibility::default)
        .as_ref())
        == next
    {
        return false;
    }
    let mut os = world.resource_mut::<OsAccessibility>();
    if !change(&mut os, next) {
        return false;
    }
    let settings = os.current();
    let scale = SystemTextScale(settings.text_factor());
    let old = world.get_resource::<SystemTextScale>().copied();
    if old.unwrap_or_default() != scale {
        world.insert_resource(scale);
    }
    tracing::info!(
        target: "regia_platform",
        "OS accessibility: high contrast {:?}, text size {:?}, reduced motion {:?}",
        settings.high_contrast,
        settings.text_scale,
        settings.reduced_motion,
    );
    if world.contains_resource::<Messages<OsAccessibilityChanged>>() {
        world.write_message(OsAccessibilityChanged { settings });
    }
    true
}

/// Follows the OS accessibility settings for as long as it lives. One per process is enough; attach
/// it to the first window, call [`Self::poll`] once per frame and drop it before the event loop ends.
///
/// [`PlatformPlugin`](crate::PlatformPlugin)'s runner owns one. A program with its own winit loop,
/// such as the editor, attaches its own.
#[cfg(has_window)]
pub struct OsAccessibilityWatcher {
    inner: crate::platform::AccessibilityWatch,
}

#[cfg(has_window)]
impl OsAccessibilityWatcher {
    /// Starts following. `wake` is called from any thread when a new value waits, so an idle event
    /// loop can run a frame. Reading the OS happens off this thread where it can block.
    #[must_use]
    pub fn attach(window: &winit::window::Window, wake: std::sync::Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            inner: crate::platform::AccessibilityWatch::start(window, wake),
        }
    }

    /// The newest settings when they changed since the last call. Never blocks and never allocates.
    pub fn poll(&mut self) -> Option<OsAccessibilitySettings> {
        self.inner.poll()
    }
}

/// The value a watcher thread hands to the event loop.
#[cfg(all(
    has_window,
    not(any(target_os = "android", target_os = "ios", target_arch = "wasm32"))
))]
#[derive(Default)]
#[allow(clippy::redundant_pub_crate)]
pub(crate) struct Mailbox {
    fresh: std::sync::atomic::AtomicBool,
    value: std::sync::Mutex<OsAccessibilitySettings>,
}

#[cfg(all(
    has_window,
    not(any(target_os = "android", target_os = "ios", target_arch = "wasm32"))
))]
impl Mailbox {
    /// Stores `settings`; returns whether they differ from the last ones, in which case the reader
    /// has something to take.
    pub(crate) fn put(&self, settings: OsAccessibilitySettings) -> bool {
        let mut value = self
            .value
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *value == settings {
            return false;
        }
        *value = settings;
        self.fresh.store(true, std::sync::atomic::Ordering::Release);
        true
    }

    /// The stored settings when they are new.
    pub(crate) fn take(&self) -> Option<OsAccessibilitySettings> {
        if !self.fresh.swap(false, std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        Some(
            *self
                .value
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOUD: OsAccessibilitySettings = OsAccessibilitySettings {
        high_contrast: Some(true),
        text_scale: Some(1.5),
        reduced_motion: Some(true),
    };

    fn world() -> World {
        let mut world = World::new();
        world.init_resource::<OsAccessibility>();
        world.init_resource::<Messages<OsAccessibilityChanged>>();
        world
    }

    fn written(world: &mut World) -> Vec<OsAccessibilitySettings> {
        world
            .resource_mut::<Messages<OsAccessibilityChanged>>()
            .drain()
            .map(|m| m.settings)
            .collect()
    }

    #[test]
    fn a_report_updates_the_value_the_text_scale_and_writes_one_message() {
        let mut world = world();
        assert!(report_os_accessibility(&mut world, LOUD));
        assert_eq!(world.resource::<OsAccessibility>().current(), LOUD);
        assert_eq!(*world.resource::<SystemTextScale>(), SystemTextScale(1.5));
        assert!(
            !report_os_accessibility(&mut world, LOUD),
            "same again is no change"
        );
        assert_eq!(written(&mut world), [LOUD]);
        assert!(report_os_accessibility(
            &mut world,
            OsAccessibilitySettings::default()
        ));
        assert_eq!(*world.resource::<SystemTextScale>(), SystemTextScale(1.0));
    }

    #[test]
    fn a_simulated_value_holds_over_real_reports_until_cleared() {
        let mut world = world();
        assert!(simulate_os_accessibility(&mut world, Some(LOUD)));
        let quiet = OsAccessibilitySettings {
            text_scale: Some(1.25),
            ..OsAccessibilitySettings::default()
        };
        assert!(
            !report_os_accessibility(&mut world, quiet),
            "hidden by the simulation"
        );
        assert_eq!(world.resource::<OsAccessibility>().current(), LOUD);
        assert_eq!(world.resource::<OsAccessibility>().reported(), quiet);
        assert!(simulate_os_accessibility(&mut world, None));
        assert_eq!(world.resource::<OsAccessibility>().current(), quiet);
        assert_eq!(*world.resource::<SystemTextScale>(), SystemTextScale(1.25));
        assert_eq!(written(&mut world), [LOUD, quiet]);
    }

    #[test]
    fn an_unusable_text_size_reads_as_not_reported() {
        for bad in [f32::NAN, f32::INFINITY, 0.0, -1.0, 0.1, 50.0] {
            let settings = OsAccessibilitySettings {
                text_scale: Some(bad),
                ..OsAccessibilitySettings::default()
            };
            assert_eq!(settings.sanitized().text_scale, None, "{bad}");
        }
        assert_eq!(LOUD.sanitized(), LOUD);
    }

    #[test]
    fn an_unchanged_report_leaves_no_change_mark() {
        let mut world = world();
        report_os_accessibility(&mut world, LOUD);
        world.clear_trackers();
        let tick = world.change_tick();
        report_os_accessibility(&mut world, LOUD);
        let changed = world.resource_ref::<OsAccessibility>().last_changed();
        assert!(!changed.is_newer_than(tick, world.change_tick()));
    }

    #[cfg(all(
        has_window,
        not(any(target_os = "android", target_os = "ios", target_arch = "wasm32"))
    ))]
    #[test]
    fn the_mailbox_hands_over_the_newest_change_once() {
        let mailbox = Mailbox::default();
        assert!(
            !mailbox.put(OsAccessibilitySettings::default()),
            "nothing reported yet"
        );
        assert_eq!(mailbox.take(), None);
        assert!(mailbox.put(LOUD));
        assert!(!mailbox.put(LOUD));
        assert_eq!(mailbox.take(), Some(LOUD));
        assert_eq!(mailbox.take(), None);
    }
}
