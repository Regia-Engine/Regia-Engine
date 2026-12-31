//! The `UIScene` life cycle.
//!
//! An app whose `Info.plist` declares `UIApplicationSceneManifest` gets its windows' place on
//! screen, and its active and foreground changes, from a window scene. The manifest names
//! [`SceneDelegate`], so UIKit creates it when the scene connects. An app without a manifest keeps
//! the application life cycle, and its windows are shown directly.
//!
//! No borrow of the state is held across a UIKit call: showing or resizing a window calls back into
//! the application, which may create another window.

use std::cell::RefCell;

use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{declare_class, mutability, ClassType, DeclaredClass};
use objc2_foundation::{
    ns_string, CGRect, MainThreadMarker, NSBundle, NSObject, NSObjectProtocol,
};
use objc2_ui_kit::{
    UICoordinateSpace, UIInterfaceOrientation, UIResponder, UIScene, UISceneConnectionOptions,
    UISceneDelegate, UISceneSession, UITraitCollection, UIWindowScene, UIWindowSceneDelegate,
};

use super::app_state::{self, EventWrapper};
use super::scene_state::{LifecycleEffect, LifecycleGate, LifecycleSignal, LifecycleSource};
use super::window::WinitUIWindow;
use crate::event::Event;

struct TrackedWindow {
    window: Weak<WinitUIWindow>,
    /// The window was created without a size of its own, so it follows the scene's size.
    fills_scene: bool,
    /// The window was to be shown before a scene was there to show it in.
    show_pending: bool,
}

struct SceneState {
    gate: Option<LifecycleGate>,
    scene: Option<Retained<UIWindowScene>>,
    windows: Vec<TrackedWindow>,
}

thread_local! {
    // Only the main thread uses this: every caller holds a `MainThreadMarker` or a UIKit object.
    static STATE: RefCell<SceneState> =
        const { RefCell::new(SceneState { gate: None, scene: None, windows: Vec::new() }) };
}

fn with_state<R>(f: impl FnOnce(&mut SceneState) -> R) -> R {
    STATE.with(|state| f(&mut state.borrow_mut()))
}

declare_class!(
    pub(crate) struct SceneDelegate;

    unsafe impl ClassType for SceneDelegate {
        #[inherits(NSObject)]
        type Super = UIResponder;
        type Mutability = mutability::MainThreadOnly;
        const NAME: &'static str = "RegiaWindowSceneDelegate";
    }

    impl DeclaredClass for SceneDelegate {}

    unsafe impl NSObjectProtocol for SceneDelegate {}

    unsafe impl UISceneDelegate for SceneDelegate {
        #[method(scene:willConnectToSession:options:)]
        fn will_connect(
            &self,
            scene: &UIScene,
            _session: &UISceneSession,
            _options: &UISceneConnectionOptions,
        ) {
            connected(scene);
        }

        #[method(sceneDidDisconnect:)]
        fn did_disconnect(&self, scene: &UIScene) {
            disconnected(MainThreadMarker::from(self), scene);
        }

        #[method(sceneDidBecomeActive:)]
        fn did_become_active(&self, scene: &UIScene) {
            scene_signal(MainThreadMarker::from(self), scene, LifecycleSignal::BecameActive);
        }

        #[method(sceneWillResignActive:)]
        fn will_resign_active(&self, scene: &UIScene) {
            scene_signal(MainThreadMarker::from(self), scene, LifecycleSignal::WillResignActive);
        }

        #[method(sceneWillEnterForeground:)]
        fn will_enter_foreground(&self, scene: &UIScene) {
            scene_signal(MainThreadMarker::from(self), scene, LifecycleSignal::WillEnterForeground);
        }

        #[method(sceneDidEnterBackground:)]
        fn did_enter_background(&self, scene: &UIScene) {
            scene_signal(MainThreadMarker::from(self), scene, LifecycleSignal::DidEnterBackground);
        }
    }

    unsafe impl UIWindowSceneDelegate for SceneDelegate {
        #[method(windowScene:didUpdateCoordinateSpace:interfaceOrientation:traitCollection:)]
        fn did_update_geometry(
            &self,
            scene: &UIWindowScene,
            _previous_space: &ProtocolObject<dyn UICoordinateSpace>,
            _previous_orientation: UIInterfaceOrientation,
            _previous_traits: &UITraitCollection,
        ) {
            resized(scene);
        }
    }
);

/// Picks the life cycle from the main bundle and registers the delegate class, which UIKit looks up
/// by name. Runs before `UIApplicationMain`.
pub(crate) fn register(_mtm: MainThreadMarker) {
    let manifest = unsafe {
        NSBundle::mainBundle().objectForInfoDictionaryKey(ns_string!("UIApplicationSceneManifest"))
    };
    let _ = SceneDelegate::class();
    with_state(|state| state.gate = Some(LifecycleGate::new(manifest.is_some())));
}

/// The app has the scene life cycle.
pub(crate) fn in_use() -> bool {
    with_state(|state| {
        state.gate.as_ref().is_some_and(|gate| gate.source() == LifecycleSource::Scene)
    })
}

/// The size of the connected scene, which is not the screen's when iPadOS shows the app in a window.
pub(crate) fn bounds() -> Option<CGRect> {
    let scene = with_state(|state| state.scene.clone())?;
    Some(scene_bounds(&scene))
}

fn scene_bounds(scene: &UIWindowScene) -> CGRect {
    unsafe { scene.coordinateSpace() }.bounds()
}

/// Follows a new window, and puts it in the scene if one is connected.
pub(crate) fn track(window: &Retained<WinitUIWindow>, fills_scene: bool) {
    let scene = with_state(|state| {
        state.windows.retain(|tracked| tracked.window.load().is_some());
        state.windows.push(TrackedWindow {
            window: Weak::from_retained(window),
            fills_scene,
            show_pending: false,
        });
        state.scene.clone()
    });
    if let Some(scene) = scene {
        unsafe { window.setWindowScene(Some(&scene)) };
    }
}

/// The window takes the scene's size from now on.
pub(crate) fn fill(window: &WinitUIWindow) {
    with_state(|state| {
        if let Some(tracked) = state.find(window) {
            tracked.fills_scene = true;
        }
    });
    if let Some(bounds) = bounds() {
        window.setFrame(bounds);
    }
}

/// Shows the window, or remembers to when the scene connects: UIKit shows no window outside one.
pub(crate) fn show(window: &WinitUIWindow) {
    if in_use() && unsafe { window.windowScene() }.is_none() {
        with_state(|state| {
            if let Some(tracked) = state.find(window) {
                tracked.show_pending = true;
            }
        });
        return;
    }
    window.makeKeyAndVisible();
}

/// Every window that still exists.
pub(crate) fn windows() -> Vec<Retained<WinitUIWindow>> {
    with_state(|state| state.windows.iter().filter_map(|tracked| tracked.window.load()).collect())
}

/// A life cycle change from the application's notifications.
pub(crate) fn application_signal(mtm: MainThreadMarker, signal: LifecycleSignal) {
    let effect = with_state(|state| {
        state.gate.as_mut().and_then(|gate| gate.signal(LifecycleSource::Application, signal))
    });
    apply(mtm, effect);
}

fn scene_signal(mtm: MainThreadMarker, scene: &UIScene, signal: LifecycleSignal) {
    let effect = with_state(|state| {
        if !state.holds(scene) {
            return None;
        }
        state.gate.as_mut().and_then(|gate| gate.signal(LifecycleSource::Scene, signal))
    });
    apply(mtm, effect);
}

fn apply(mtm: MainThreadMarker, effects: impl IntoIterator<Item = LifecycleEffect>) {
    for effect in effects {
        match effect {
            LifecycleEffect::Resumed => {
                app_state::handle_nonuser_event(mtm, EventWrapper::StaticEvent(Event::Resumed))
            },
            LifecycleEffect::Suspended => {
                app_state::handle_nonuser_event(mtm, EventWrapper::StaticEvent(Event::Suspended))
            },
            LifecycleEffect::Occluded(occluded) => {
                app_state::send_occluded_event_for_all_windows(mtm, occluded)
            },
        }
    }
}

fn connected(scene: &UIScene) {
    if !scene.is_kind_of::<UIWindowScene>() {
        return;
    }
    // SAFETY: The class was checked above.
    let scene: Retained<UIWindowScene> = unsafe { Retained::cast(scene.retain()) };
    let windows = with_state(|state| {
        // The manifest asks for one scene. A second one is left without windows.
        if state.scene.is_some() {
            return Vec::new();
        }
        state.scene = Some(scene.clone());
        state
            .windows
            .iter_mut()
            .filter_map(|tracked| {
                let window = tracked.window.load()?;
                let show = std::mem::take(&mut tracked.show_pending) || !window.isHidden();
                Some((window, tracked.fills_scene, show))
            })
            .collect()
    });
    let bounds = scene_bounds(&scene);
    for (window, fills_scene, show) in windows {
        unsafe { window.setWindowScene(Some(&scene)) };
        if fills_scene {
            window.setFrame(bounds);
        }
        if show {
            window.makeKeyAndVisible();
        }
    }
}

/// The system reclaimed the scene, or the user closed it. The process may live on and get another
/// scene, so the windows are kept and move to it.
fn disconnected(mtm: MainThreadMarker, scene: &UIScene) {
    let effects = with_state(|state| {
        if !state.holds(scene) {
            return None;
        }
        state.gate.as_mut().map(LifecycleGate::scene_disconnected)
    });
    let Some(effects) = effects else { return };
    apply(mtm, effects);
    let held = with_state(|state| state.scene.take());
    for window in windows() {
        unsafe { window.setWindowScene(None) };
    }
    drop(held);
}

fn resized(scene: &UIWindowScene) {
    let bounds = scene_bounds(scene);
    let windows: Vec<_> = with_state(|state| {
        if !state.holds(scene) {
            return Vec::new();
        }
        state
            .windows
            .iter()
            .filter(|tracked| tracked.fills_scene)
            .filter_map(|tracked| tracked.window.load())
            .collect()
    });
    for window in windows {
        if window.frame() != bounds {
            window.setFrame(bounds);
        }
    }
}

impl SceneState {
    fn holds(&self, scene: &UIScene) -> bool {
        self.scene.as_ref().is_some_and(|held| {
            let held: *const UIWindowScene = Retained::as_ptr(held);
            std::ptr::eq(held.cast::<AnyObject>(), (scene as *const UIScene).cast())
        })
    }

    fn find(&mut self, window: &WinitUIWindow) -> Option<&mut TrackedWindow> {
        self.windows.iter_mut().find(|tracked| {
            tracked.window.load().is_some_and(|held| std::ptr::eq(&*held, window))
        })
    }
}
