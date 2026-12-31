//! Which UIKit life cycle drives the event loop, without any UIKit type.
//!
//! An app whose `Info.plist` has a `UIApplicationSceneManifest` gets its active and foreground
//! changes through its scene; UIKit still posts the application notifications of the same names,
//! and counting both would suspend or resume twice.

/// Where active and foreground changes are taken from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LifecycleSource {
    /// `UIApplication` notifications.
    Application,
    /// The window scene's delegate.
    Scene,
}

/// One active or foreground change, from either source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LifecycleSignal {
    /// The app or scene became active.
    BecameActive,
    /// The app or scene is about to stop being active.
    WillResignActive,
    /// The app or scene is about to be on screen.
    WillEnterForeground,
    /// The app or scene left the screen.
    DidEnterBackground,
}

/// What the event loop reports for a signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LifecycleEffect {
    /// `Event::Resumed`.
    Resumed,
    /// `Event::Suspended`.
    Suspended,
    /// `WindowEvent::Occluded` for every window.
    Occluded(bool),
}

/// Turns the signals of one source into effects and drops those of the other.
#[derive(Debug)]
pub(crate) struct LifecycleGate {
    source: LifecycleSource,
    active: bool,
    background: bool,
}

impl LifecycleGate {
    /// `scene_manifest`: the main bundle declares `UIApplicationSceneManifest`.
    pub(crate) fn new(scene_manifest: bool) -> Self {
        let source = if scene_manifest {
            LifecycleSource::Scene
        } else {
            LifecycleSource::Application
        };
        Self {
            source,
            active: false,
            background: false,
        }
    }

    /// The life cycle in use.
    pub(crate) fn source(&self) -> LifecycleSource {
        self.source
    }

    /// A signal from `source`. Scene signals that change nothing are dropped; the application's
    /// pass through, because UIKit posts each of them once per change.
    pub(crate) fn signal(
        &mut self,
        source: LifecycleSource,
        signal: LifecycleSignal,
    ) -> Option<LifecycleEffect> {
        if source != self.source {
            return None;
        }
        let (changed, effect) = match signal {
            LifecycleSignal::BecameActive => (
                !std::mem::replace(&mut self.active, true),
                LifecycleEffect::Resumed,
            ),
            LifecycleSignal::WillResignActive => (
                std::mem::replace(&mut self.active, false),
                LifecycleEffect::Suspended,
            ),
            LifecycleSignal::WillEnterForeground => (
                std::mem::replace(&mut self.background, false),
                LifecycleEffect::Occluded(false),
            ),
            LifecycleSignal::DidEnterBackground => (
                !std::mem::replace(&mut self.background, true),
                LifecycleEffect::Occluded(true),
            ),
        };
        (changed || source == LifecycleSource::Application).then_some(effect)
    }

    /// The scene went away (the system reclaimed it, or the user closed it in the app switcher).
    pub(crate) fn scene_disconnected(&mut self) -> Vec<LifecycleEffect> {
        [
            LifecycleSignal::WillResignActive,
            LifecycleSignal::DidEnterBackground,
        ]
        .into_iter()
        .filter_map(|signal| self.signal(LifecycleSource::Scene, signal))
        .collect()
    }
}
