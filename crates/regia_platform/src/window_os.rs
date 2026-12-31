// SPDX-License-Identifier: MPL-2.0
//! The OS half of the window layer: winit handles and the system that applies [`Window`] changes
//! (feature `window`, spec 76 § 2.1).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use regia_app::prelude::*;

use crate::cursor_grab::{
    CURSOR_GRAB_CONFINED_FALLBACK_LOCKED, CURSOR_GRAB_LOCKED_FALLBACK_CONFINED, CursorGrabApplied,
    CursorGrabState,
};
use crate::display_modes::{
    EXCLUSIVE_UNAVAILABLE_FIXED_WINDOW, EXCLUSIVE_UNAVAILABLE_WAYLAND, FULLSCREEN_NO_MONITOR, FullscreenPlan,
    MonitorInfo, MonitorSelector, Monitors, VideoModeInfo, exclusive_yields_on_focus_loss, plan_fullscreen,
};
use crate::window::{CreationSize, plan_creation_size};
use crate::window::{
    CursorCalls, CursorGrab, CursorRelease, ImeCursorArea, MonitorExtent, PrimaryWindow, Window, WindowMode,
    WindowRefusal, WindowStatus, default_app_id, plan_window_size,
};
use crate::{FocusWindow, WindowFocused};

/// OS window handles by entity, for the renderer (specs/11 § 1 `RawHandleWrapper`).
#[derive(Resource, Default, Clone)]
pub struct WindowHandles {
    handles: HashMap<Entity, Arc<winit::window::Window>>,
}

impl WindowHandles {
    /// The OS window of `entity`.
    pub fn get(&self, entity: Entity) -> Option<&Arc<winit::window::Window>> {
        self.handles.get(&entity)
    }
    /// All windows.
    pub fn iter(&self) -> impl Iterator<Item = (Entity, &Arc<winit::window::Window>)> {
        self.handles.iter().map(|(e, w)| (*e, w))
    }
    /// Asks the OS to draw the user's attention to the window of `entity` (taskbar flash, urgency
    /// hint) until it is focused. Returns false if `entity` has no OS window. No effect on Android.
    pub fn request_user_attention(&self, entity: Entity) -> bool {
        match self.handles.get(&entity) {
            Some(window) => {
                window.request_user_attention(Some(winit::window::UserAttentionType::Informational));
                true
            }
            None => false,
        }
    }
    pub(crate) fn insert(&mut self, entity: Entity, window: Arc<winit::window::Window>) {
        self.handles.insert(entity, window);
    }
    pub(crate) fn remove(&mut self, entity: Entity) {
        self.handles.remove(&entity);
    }
}

/// The OS display connection, for creating the GPU instance (wgpu needs it for GLES/Wayland).
#[derive(Resource, Clone)]
pub struct DisplayHandle(pub winit::event_loop::OwnedDisplayHandle);

/// `attrs` with the [`crate::MobileScreen`] options applied (iOS: valid orientations, edges that
/// defer system gestures, a hidden home indicator, no status bar; spec 140 § 4 rule 5, § 6.1).
/// Other platforms ignore them.
pub(crate) fn with_mobile_screen(
    attrs: winit::window::WindowAttributes,
    screen: &crate::MobileScreen,
) -> winit::window::WindowAttributes {
    #[cfg(target_os = "ios")]
    {
        use winit::platform::ios::WindowAttributesExtIOS;
        attrs
            .with_valid_orientations(valid_orientations(screen.orientation))
            .with_preferred_screen_edges_deferring_system_gestures(deferred_edges(
                screen.defer_system_edge_gestures,
            ))
            .with_prefers_home_indicator_hidden(screen.hide_home_indicator)
            .with_prefers_status_bar_hidden(true)
    }
    #[cfg(not(target_os = "ios"))]
    {
        let _ = screen;
        attrs
    }
}

#[cfg(target_os = "ios")]
fn valid_orientations(orientation: crate::ScreenOrientation) -> winit::platform::ios::ValidOrientations {
    use winit::platform::ios::ValidOrientations;
    match orientation {
        crate::ScreenOrientation::Landscape => ValidOrientations::Landscape,
        crate::ScreenOrientation::Portrait => ValidOrientations::Portrait,
        crate::ScreenOrientation::All => ValidOrientations::LandscapeAndPortrait,
    }
}

#[cfg(target_os = "ios")]
fn deferred_edges(defer: bool) -> winit::platform::ios::ScreenEdge {
    use winit::platform::ios::ScreenEdge;
    if defer { ScreenEdge::ALL } else { ScreenEdge::NONE }
}

/// The runner calls these on the main thread, where winit applies them in place.
#[cfg(target_os = "ios")]
impl crate::mobile_screen::MobileScreenTarget for winit::window::Window {
    fn set_orientation(&self, orientation: crate::ScreenOrientation) {
        use winit::platform::ios::WindowExtIOS;
        self.set_valid_orientations(valid_orientations(orientation));
    }

    fn set_defer_edge_gestures(&self, defer: bool) {
        use winit::platform::ios::WindowExtIOS;
        self.set_preferred_screen_edges_deferring_system_gestures(deferred_edges(defer));
    }

    fn set_home_indicator_hidden(&self, hidden: bool) {
        use winit::platform::ios::WindowExtIOS;
        self.set_prefers_home_indicator_hidden(hidden);
    }
}

/// The attributes the OS window is created with, and the index into `monitors` of the monitor a
/// fullscreen window opens on (`None`: it opens windowed). A fullscreen window opens borderless on
/// the monitor [`creation_monitor`] resolves; with no monitor listed it opens windowed and the
/// first `apply_window_changes` asks again, so no fullscreen request goes out without an output.
pub(crate) fn window_attributes(
    window: &Window,
    monitors: &ListedMonitors,
) -> (winit::window::WindowAttributes, Option<usize>) {
    let monitor = creation_monitor(window, monitors);
    let handle = monitor.and_then(|index| monitors.handles.get(index)).cloned();
    let monitor = monitor.filter(|_| handle.is_some());
    (
        window_attributes_for(window, crate::platform::FIXED_WINDOW, handle),
        monitor,
    )
}

/// The monitor a fullscreen window opens on: the exclusive request's monitor, else
/// [`Window::monitor`], resolved by [`plan_fullscreen`] against the list (before the window exists
/// no monitor is current, so `Current` is the primary, else the first listed). `None` for a
/// windowed window and when no monitor is listed.
fn creation_monitor(window: &Window, monitors: &ListedMonitors) -> Option<usize> {
    let by_index = match window.mode {
        WindowMode::Windowed => return None,
        WindowMode::BorderlessFullscreen => None,
        WindowMode::ExclusiveFullscreen(request) => request.monitor.map(MonitorSelector::ByIndex),
    };
    let selector = by_index.as_ref().or(window.monitor.as_ref());
    match plan_fullscreen(
        WindowMode::BorderlessFullscreen,
        selector,
        crate::platform::FIXED_WINDOW,
        None,
        &monitors.infos,
        monitors.current,
    ) {
        Ok(FullscreenPlan::Borderless { monitor, .. } | FullscreenPlan::Exclusive { monitor, .. }) => {
            Some(monitor)
        }
        Ok(FullscreenPlan::Windowed) | Err(_) => None,
    }
}

/// The mode an OS window is in once created: a fullscreen window opened on a monitor is borderless
/// (an exclusive one switches on the first frame, ADR-10274); one with no monitor to open on is
/// windowed until the first frame asks again.
pub(crate) fn created_mode(mode: WindowMode, on_monitor: bool) -> WindowMode {
    match mode {
        WindowMode::Windowed => WindowMode::Windowed,
        _ if on_monitor => WindowMode::BorderlessFullscreen,
        _ => WindowMode::Windowed,
    }
}

/// [`window_attributes`] for a platform whose window is (`fixed`) or is not the screen. A fixed
/// window gets no inner size: winit's UIKit backend makes the `UIWindow` exactly the requested
/// size, so the desktop default (1280x720 logical, 3840x2160 at 3x) was larger than an iPhone's
/// screen and every frame rendered ~2.6x its pixels (ADR-10753). Android ignores the size anyway.
/// `monitor` is the output a fullscreen window opens on; without one the window opens windowed.
fn window_attributes_for(
    window: &Window,
    fixed: bool,
    monitor: Option<winit::monitor::MonitorHandle>,
) -> winit::window::WindowAttributes {
    let attrs = winit::window::Window::default_attributes().with_title(window.title.clone());
    let attrs = if fixed {
        attrs
    } else {
        attrs.with_inner_size(winit::dpi::LogicalSize::new(
            window.logical_size.0,
            window.logical_size.1,
        ))
    };
    let attrs = attrs
        .with_resizable(window.resizable)
        .with_decorations(window.decorations);
    let app_id = window.app_id.clone().unwrap_or_else(default_app_id);
    let attrs = crate::platform::with_app_id(attrs, &app_id);
    match (window.mode, monitor) {
        (WindowMode::Windowed, _) | (_, None) => attrs,
        // Exclusive needs the monitor's video modes, which the window layer reads from the live
        // window: the window opens borderless and the first `apply_window_changes` switches it
        // (`creation_baseline` records it as borderless so that change is seen; ADR-10274).
        (WindowMode::BorderlessFullscreen | WindowMode::ExclusiveFullscreen(_), Some(monitor)) => {
            attrs.with_fullscreen(Some(winit::window::Fullscreen::Borderless(Some(monitor))))
        }
    }
}

/// `PostUpdate`: hands a changed [`ImeCursorArea`] to its OS window (the primary window when it
/// names none), so the input method's candidate window opens next to the focused field's caret
/// (ADR-7208). The same rect is not sent twice; a window without an OS handle yet is retried.
pub(crate) fn apply_ime_cursor_area(
    area: Res<ImeCursorArea>,
    handles: Option<Res<WindowHandles>>,
    primary: Query<Entity, With<PrimaryWindow>>,
    mut applied: Local<Option<(Entity, [f32; 4])>>,
) {
    let Some(rect) = area.rect else {
        return;
    };
    let Some(entity) = area.window.or_else(|| primary.iter().next()) else {
        return;
    };
    if *applied == Some((entity, rect)) {
        return;
    }
    let Some(os) = handles.as_ref().and_then(|h| h.get(entity)) else {
        return;
    };
    crate::platform::set_ime_cursor_area(os, rect);
    *applied = Some((entity, rect));
}

/// The state a freshly created OS window is in: `window_attributes` carries title, size,
/// resizable, decorations, app id and mode; the cursor is visible and free and the IME is off.
/// `created` is the mode it was created in ([`created_mode`]): an exclusive window is created
/// borderless, and a fullscreen window with no monitor windowed, so the first frame applies the
/// requested mode.
pub(crate) fn creation_baseline(window: &Window, created: WindowMode) -> Window {
    Window {
        cursor_visible: true,
        cursor_grab: CursorGrab::None,
        ime_enabled: false,
        // Created as the default arrow. A component image differs from this and is queued.
        cursor_image: None,
        mode: created,
        ..window.clone()
    }
}

/// Once-per-process notes for a grab mode this backend cannot do.
///
/// `pub(crate)` because it is a parameter of `apply_window_changes`, and a `pub(crate)` system
/// cannot name a module-private type.
#[derive(Default)]
pub(crate) struct GrabFallbackLog {
    /// `Locked` fell back to `Confined` (Windows, X11, or Wayland when `Locked` was refused).
    locked_as_confined: bool,
    /// `Confined` fell back to `Locked` (macOS).
    confined_as_locked: bool,
}

impl GrabFallbackLog {
    /// Logs a platform fallback at debug level once per process.
    fn note(&mut self, applied: CursorGrabApplied) {
        match applied.fallback {
            Some(CURSOR_GRAB_LOCKED_FALLBACK_CONFINED) if !self.locked_as_confined => {
                self.locked_as_confined = true;
                tracing::debug!(
                    target: "regia_platform",
                    backend = applied.backend.name(),
                    "CursorGrab::Locked fell back to Confined on {}",
                    applied.backend.name()
                );
            }
            Some(CURSOR_GRAB_CONFINED_FALLBACK_LOCKED) if !self.confined_as_locked => {
                self.confined_as_locked = true;
                tracing::debug!(
                    target: "regia_platform",
                    backend = applied.backend.name(),
                    "CursorGrab::Confined fell back to Locked on {}",
                    applied.backend.name()
                );
            }
            _ => {}
        }
    }
}

/// Whether this frame must talk to the OS window.
///
/// A refused grab stays different from the stored snapshot, and the component is not marked
/// changed again, so `grab_pending` is what makes the next frame retry.
fn should_apply_window(first_sight: bool, component_changed: bool, grab_pending: bool) -> bool {
    first_sight || component_changed || grab_pending
}

/// A snapshot stored after this frame's OS calls: the grab stays `previous_grab` when the
/// request failed in a way worth retrying (a transient OS error), so the next change or sight
/// tries it again. A refusal that is final (the platform has no grab at all) is stored as the
/// requested grab instead, so a game that writes `Window` every frame does not retry and re-log
/// it every frame (ADR-5789).
fn applied_window(window: &Window, previous_grab: CursorGrab, grab_final: bool) -> Window {
    let mut stored = window.clone();
    if !grab_final {
        stored.cursor_grab = previous_grab;
    }
    stored
}

/// The kept OS window's state before the next stage builds (ADR-11289), for its first diff.
#[derive(Component)]
pub(crate) struct KeptWindowState(pub(crate) Window);

/// First diff's OS state. A kept window's snapshot predates the new stage's build and Startup,
/// so edits there still reach the OS while unchanged grabs/modes are not applied again.
fn first_window_state(window: &Window, kept: bool, state: Option<&KeptWindowState>) -> Window {
    match state {
        Some(state) => state.0.clone(),
        None if kept => window.clone(),
        None => creation_baseline(window, created_mode(window.mode, true)),
    }
}

/// The window, its change ticks, status, stage marker, pre-swap OS state and effective grab state.
type WindowRow = (
    Entity,
    Ref<'static, Window>,
    Option<&'static mut WindowStatus>,
    Has<crate::stages::KeptWindow>,
    Option<&'static mut KeptWindowState>,
    Option<&'static mut CursorGrabState>,
);

/// `PostUpdate`: applies changed [`Window`] components to their OS windows.
///
/// Pinned to the main thread with [`NonSendMarker`]: winit's window setters post to the
/// event-loop thread and block when called off it (on Windows `set_cursor_grab` /
/// `set_cursor_visible` wait on `rx.recv()`), so running this on a task-pool thread deadlocks the
/// frame loop while the main thread is inside `App::update` waiting for this system.
pub(crate) fn apply_window_changes(
    _main: NonSendMarker,
    mut windows: Query<WindowRow>,
    handles: Res<WindowHandles>,
    // What each OS window was last given, and the windows whose size went out before the OS
    // reported their own size (ADR-7979).
    mut memory: Local<(HashMap<Entity, Window>, HashSet<Entity>)>,
    mut grab_fallback_logged: Local<GrabFallbackLog>,
    release: Option<Res<CursorRelease>>,
    // The OS cursor call counts, and the cursor image changes the runner applies after the update.
    (mut calls, mut images): (
        Option<ResMut<CursorCalls>>,
        Option<ResMut<crate::cursor_image::PendingCursorImages>>,
    ),
) {
    // A system overlay holds the cursor (ADR-7349): the OS gets a free, visible cursor and the
    // components' own values wait until it lets go. A change of the hold re-checks every window.
    let hold = release.as_deref().copied().unwrap_or_default();
    let (previous, unoriented) = &mut *memory;
    let hold_changed = release.is_some_and(|r| r.is_changed());
    for (entity, component, mut status, kept, mut state, mut grab_state) in &mut windows {
        let Some(os) = handles.get(entity) else { continue };
        // The first time an OS window is seen, diff against what it was created with: the cursor,
        // grab and IME state never go into the creation attributes, so a value set before this
        // system first ran must still reach the OS.
        let first_sight = !previous.contains_key(&entity);
        // A window a stage change kept (ADR-11184) has its snapshot's state: a new stage may
        // have edited the component. A creation baseline would reapply an unchanged mode/grab.
        let old = previous
            .entry(entity)
            .or_insert_with(|| first_window_state(&component, kept, state.as_deref()));
        let Some(plan) = plan_cursor_changes(
            &component,
            old,
            hold,
            first_sight || component.is_changed() || hold_changed,
        ) else {
            continue;
        };
        let window = os_view(&component, hold);
        if window.title != old.title {
            os.set_title(&window.title);
        }
        if window.resizable != old.resizable {
            os.set_resizable(window.resizable);
        }
        if window.decorations != old.decorations {
            os.set_decorations(window.decorations);
        }
        if let Some(visible) = plan.set_visible {
            os.set_cursor_visible(visible);
            if let Some(calls) = calls.as_deref_mut() {
                calls.visible_calls += 1;
                calls.last_visible = visible;
            }
        }
        if window.ime_enabled != old.ime_enabled {
            os.set_ime_allowed(window.ime_enabled);
        }
        // Creating an OS cursor needs the active event loop: the runner applies the queue after
        // the update.
        if window.cursor_image != old.cursor_image
            && let Some(images) = images.as_deref_mut()
        {
            images.0.push((entity, window.cursor_image.clone()));
        }
        let previous_grab = old.cursor_grab;
        let grab_final = if plan.set_grab {
            if let Some(calls) = calls.as_deref_mut() {
                calls.grab_calls += 1;
                calls.last_grab = window.cursor_grab;
            }
            match crate::platform::apply_cursor_grab(os, window.cursor_grab) {
                Ok(applied) => {
                    grab_fallback_logged.note(applied);
                    if let Some(state) = grab_state.as_deref_mut() {
                        state.record_applied(applied, hold.0);
                    }
                    true
                }
                Err(err) => {
                    // Retries (component unchanged) stay quiet: the first refusal is the one to log.
                    if first_sight || component.is_changed() || hold_changed {
                        tracing::warn!(
                            target: "regia_platform",
                            code = err.code(),
                            backend = err.backend.name(),
                            "{err}"
                        );
                    }
                    let final_refusal = err.is_final();
                    if let Some(state) = grab_state.as_deref_mut() {
                        state.record_error(err, hold.0);
                    }
                    // `NotSupported` never changes: record the request as applied so it is not
                    // retried every frame.
                    final_refusal
                }
            }
        } else {
            if let Some(state) = grab_state.as_deref_mut() {
                if first_sight {
                    state.backend = crate::platform::cursor_grab_backend(os);
                }
                if window.cursor_grab == CursorGrab::None
                    && (state.error.is_some() || state.requested != CursorGrab::None)
                {
                    state.clear_abandoned_error(hold.0);
                } else if state.held_by_release != hold.0 {
                    state.held_by_release = hold.0;
                }
            }
            true
        };
        // A fullscreen window moves when its monitor selector changes.
        let mode_changed =
            window.mode != old.mode || (window.mode.is_fullscreen() && window.monitor != old.monitor);
        let size_changed = window.logical_size != old.logical_size;
        // A size applied before the OS reported the window's size went out unclamped (the
        // monitor's orientation was unknown); apply it again once the size is known (ADR-7979).
        let reorient =
            unoriented.contains(&entity) && window.physical_size.0 > 0 && window.physical_size.1 > 0;
        // A new windowed window's creation size went out before it had a monitor: plan it now
        // (ADR-14499). A kept window was planned by the stage that made it; a fixed window is the
        // screen and a fullscreen one covers its monitor.
        let creation = first_sight
            && !kept
            && !size_changed
            && !crate::platform::FIXED_WINDOW
            && window.mode == WindowMode::Windowed
            && old.mode == WindowMode::Windowed;
        if mode_changed || size_changed || first_sight || reorient {
            // The monitor the window is on now: what a size request is clamped to (ADR-7880).
            let monitor = os.current_monitor().map(|m| MonitorExtent {
                physical_size: (m.size().width, m.size().height),
                scale_factor: m.scale_factor(),
            });
            // The runner spawns every OS window with a status; one removed by the game is not
            // recorded, but its requests still go through the same planning.
            let mut next = status.as_deref().cloned().unwrap_or_default();
            next.monitor = monitor;
            if mode_changed || size_changed {
                next.refused = None;
            }
            if mode_changed {
                apply_mode(os, &window, &mut next);
            }
            if size_changed || reorient {
                if apply_size(os, &window, &mut next) {
                    unoriented.remove(&entity);
                } else {
                    unoriented.insert(entity);
                }
            } else if creation && !apply_creation_size(os, &window, &mut next) {
                unoriented.insert(entity);
            }
            if let Some(status) = status.as_deref_mut()
                && *status != next
            {
                *status = next;
            }
        }
        *old = applied_window(&window, previous_grab, grab_final);
        if let Some(state) = state.as_deref_mut() {
            state.0.clone_from(old);
        }
    }
    prune_previous(previous, |entity| {
        handles.get(entity).is_some() && windows.contains(entity)
    });
    unoriented.retain(|entity| previous.contains_key(entity));
}

/// Passes `window.mode` to the OS, or records why the platform refuses it (ADR-7880). A
/// fullscreen request is planned against the monitor list ([`plan_fullscreen`], ADR-10274): the
/// monitor [`Window::monitor`] (or the exclusive request) selects, else the current one; for
/// exclusive, the closest video mode there, or borderless with the reason where the platform has no
/// exclusive mode. Borderless always names its monitor's handle; with no monitor listed the request
/// is refused (`fullscreen_no_monitor`) rather than leaving the output to the compositor.
fn apply_mode(os: &winit::window::Window, window: &Window, status: &mut WindowStatus) {
    let unavailable = exclusive_unavailable(os);
    let listed = window.mode.is_fullscreen().then(|| enumerate_monitors(os));
    let (infos, current) = listed
        .as_ref()
        .map_or((&[][..], None), |l| (&l.infos[..], l.current));
    // The plan indexes the list it was given, so a missing handle cannot happen; refuse rather
    // than send a fullscreen request with no output if it ever does.
    let borderless_on = |monitor: usize| {
        listed
            .as_ref()
            .and_then(|l| l.handles.get(monitor))
            .map(|handle| winit::window::Fullscreen::Borderless(Some(handle.clone())))
    };
    match plan_fullscreen(
        window.mode,
        window.monitor.as_ref(),
        crate::platform::FIXED_WINDOW,
        unavailable,
        infos,
        current,
    ) {
        Ok(plan) => {
            let (fullscreen, applied, video_mode, fallback, on) = match plan {
                FullscreenPlan::Windowed => (None, WindowMode::Windowed, None, None, None),
                FullscreenPlan::Borderless { monitor, fallback } => {
                    let Some(borderless) = borderless_on(monitor) else {
                        refuse(window, status, FULLSCREEN_NO_MONITOR);
                        return;
                    };
                    (
                        Some(borderless),
                        WindowMode::BorderlessFullscreen,
                        None,
                        fallback,
                        Some(monitor),
                    )
                }
                FullscreenPlan::Exclusive {
                    monitor,
                    mode,
                    chosen,
                    note,
                } => {
                    let handle = listed
                        .as_ref()
                        .and_then(|l| l.modes.get(monitor))
                        .and_then(|modes| modes.get(mode))
                        .cloned();
                    // The plan indexes the list it was given, so a missing handle cannot happen;
                    // stay borderless rather than guess if it ever does. A mode the OS says it
                    // would refuse stays borderless too (winit's switch asserts success).
                    let tested = handle.map(|handle| {
                        let test = crate::platform::test_exclusive_mode(&handle);
                        (handle, test)
                    });
                    match tested {
                        Some((handle, Ok(()))) => (
                            Some(winit::window::Fullscreen::Exclusive(handle)),
                            window.mode,
                            Some(chosen),
                            note,
                            Some(monitor),
                        ),
                        tested => {
                            let result = tested.map(|(_, test)| test);
                            if let Some(Err(result)) = result {
                                tracing::warn!(
                                    target: "regia_platform",
                                    "exclusive fullscreen {}x{} at {} mHz: the OS refuses the mode \
                                     (display change test result {result})",
                                    chosen.size.0,
                                    chosen.size.1,
                                    chosen.refresh_millihertz
                                );
                            }
                            let Some(borderless) = borderless_on(monitor) else {
                                refuse(window, status, FULLSCREEN_NO_MONITOR);
                                return;
                            };
                            (
                                Some(borderless),
                                WindowMode::BorderlessFullscreen,
                                None,
                                // `Ok` was taken by the arm above.
                                Some(
                                    exclusive_outcome(result)
                                        .err()
                                        .unwrap_or(crate::EXCLUSIVE_MODE_REFUSED),
                                ),
                                Some(monitor),
                            )
                        }
                    }
                }
            };
            if let Some(code) = fallback {
                tracing::info!(
                    target: "regia_platform",
                    "fullscreen {:?}: {} ({code})",
                    window.mode,
                    fallback_reason(code)
                );
            }
            if let Some(chosen) = video_mode {
                tracing::info!(
                    target: "regia_platform",
                    "exclusive fullscreen: {}x{} at {} mHz, {} bpp (asked {:?})",
                    chosen.size.0,
                    chosen.size.1,
                    chosen.refresh_millihertz,
                    chosen.bit_depth,
                    window.mode
                );
            }
            os.set_fullscreen(fullscreen);
            status.applied_mode = Some(applied);
            status.applied_video_mode = video_mode;
            status.fullscreen_fallback = fallback;
            status.exclusive_yielded = false;
            status.fullscreen_monitor = on;
            status.fullscreen_monitor_name =
                on.and_then(|index| infos.get(index)).and_then(|m| m.name.clone());
            status.mode_requests += 1;
        }
        Err(code) => refuse(window, status, code),
    }
}

/// What an exclusive plan becomes once its mode handle is looked up and tested (ADR-10274):
/// `None` is a handle missing from the list (`exclusive_no_video_modes`), `Some(Err(_))` a mode
/// the OS said it would refuse (`exclusive_mode_refused`).
fn exclusive_outcome(tested: Option<Result<(), i32>>) -> Result<(), &'static str> {
    match tested {
        None => Err(crate::EXCLUSIVE_NO_VIDEO_MODES),
        Some(Err(_)) => Err(crate::EXCLUSIVE_MODE_REFUSED),
        Some(Ok(())) => Ok(()),
    }
}

/// The log line's reason for a fallback code (ADR-10274).
fn fallback_reason(code: &str) -> &'static str {
    match code {
        EXCLUSIVE_UNAVAILABLE_WAYLAND => {
            "Wayland gives clients no way to change an output's mode, using borderless fullscreen"
        }
        EXCLUSIVE_UNAVAILABLE_FIXED_WINDOW => "the window is always the whole screen here, kept as it is",
        crate::EXCLUSIVE_NO_MONITOR => "the OS reports no monitor, using borderless fullscreen",
        crate::EXCLUSIVE_NO_VIDEO_MODES => "the monitor reports no video modes, using borderless fullscreen",
        crate::EXCLUSIVE_MODE_REFUSED => "the OS would refuse the video mode, using borderless fullscreen",
        crate::MONITOR_NOT_FOUND => {
            "the requested monitor is not connected, using the current one (else the primary, else the first)"
        }
        FULLSCREEN_NO_MONITOR => "the OS reports no monitor, the window keeps its mode",
        _ => "using borderless fullscreen",
    }
}

/// True when the display connection is Wayland (not Xwayland).
fn wayland_display(window: &winit::window::Window) -> bool {
    use winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
    matches!(
        window.display_handle().map(|handle| handle.as_raw()),
        Ok(RawDisplayHandle::Wayland(_))
    )
}

/// Why this window's display connection has no exclusive mode (ADR-10274).
fn exclusive_unavailable(window: &winit::window::Window) -> Option<&'static str> {
    classify_exclusive(crate::platform::FIXED_WINDOW, wayland_display(window))
}

/// Pure half of `exclusive_unavailable`: a fixed window wins over Wayland.
fn classify_exclusive(fixed: bool, wayland: bool) -> Option<&'static str> {
    if fixed {
        Some(EXCLUSIVE_UNAVAILABLE_FIXED_WINDOW)
    } else if wayland {
        Some(EXCLUSIVE_UNAVAILABLE_WAYLAND)
    } else {
        None
    }
}

/// The monitor list as winit reports it, with the handles a fullscreen request needs.
pub(crate) struct ListedMonitors {
    /// Each monitor, in the OS's order.
    pub(crate) infos: Vec<MonitorInfo>,
    /// The handle of each monitor in `infos`.
    handles: Vec<winit::monitor::MonitorHandle>,
    /// The video mode handles of each monitor in `infos`.
    modes: Vec<Vec<winit::monitor::VideoModeHandle>>,
    /// The index of the monitor the window is on, when there is a window and the OS says.
    current: Option<usize>,
}

/// Enumerates the monitors and their video modes through `window` (ADR-10274).
fn enumerate_monitors(window: &winit::window::Window) -> ListedMonitors {
    list_monitors(
        window.available_monitors(),
        window.primary_monitor(),
        window.current_monitor(),
    )
}

/// Enumerates the monitors through the event loop, before a window exists: none is current.
pub(crate) fn event_loop_monitors(event_loop: &winit::event_loop::ActiveEventLoop) -> ListedMonitors {
    list_monitors(
        event_loop.available_monitors(),
        event_loop.primary_monitor(),
        None,
    )
}

/// The list behind [`enumerate_monitors`] and [`event_loop_monitors`].
pub(crate) fn list_monitors(
    available: impl Iterator<Item = winit::monitor::MonitorHandle>,
    primary: Option<winit::monitor::MonitorHandle>,
    current: Option<winit::monitor::MonitorHandle>,
) -> ListedMonitors {
    let mut listed = ListedMonitors {
        infos: Vec::new(),
        handles: Vec::new(),
        modes: Vec::new(),
        current: None,
    };
    for monitor in available {
        let modes: Vec<_> = monitor.video_modes().collect();
        let is_current = current.as_ref() == Some(&monitor);
        if is_current && listed.current.is_none() {
            listed.current = Some(listed.infos.len());
        }
        listed.infos.push(MonitorInfo {
            name: monitor.name(),
            physical_size: (monitor.size().width, monitor.size().height),
            position: (monitor.position().x, monitor.position().y),
            scale_factor: monitor.scale_factor(),
            refresh_millihertz: monitor.refresh_rate_millihertz(),
            primary: primary.as_ref() == Some(&monitor),
            current: is_current,
            video_modes: modes
                .iter()
                .map(|m| VideoModeInfo {
                    size: (m.size().width, m.size().height),
                    refresh_millihertz: m.refresh_rate_millihertz(),
                    bit_depth: m.bit_depth(),
                })
                .collect(),
        });
        listed.modes.push(modes);
        listed.handles.push(monitor);
    }
    listed
}

/// The extent a borderless window gets on each monitor of `listed` (ADR-20134).
fn fullscreen_extents(listed: &ListedMonitors, fractional: bool) -> Vec<MonitorExtent> {
    listed
        .handles
        .iter()
        .map(|handle| crate::platform::fullscreen_extent(handle, fractional))
        .collect()
}

/// Fills [`Monitors`] and [`crate::FullscreenOutputs`] when the primary window opens, so `Startup`
/// systems can read them (ADR-20134). `listed` is the list from before the window existed, at the
/// desktop modes; `os` says which monitor the window opened on, when the OS knows already.
pub(crate) fn publish_monitors(
    world: &mut World,
    listed: &ListedMonitors,
    os: &winit::window::Window,
    fractional: bool,
) {
    let current = os
        .current_monitor()
        .and_then(|on| listed.handles.iter().position(|handle| *handle == on));
    let mut infos = listed.infos.clone();
    if let Some(info) = current.and_then(|index| infos.get_mut(index)) {
        info.current = true;
    }
    if let Some(mut outputs) = world.get_resource_mut::<crate::FullscreenOutputs>() {
        outputs.set_fractional(fractional);
        outputs.update(&[], &infos, fullscreen_extents(listed, fractional), None);
    }
    if let Some(mut monitors) = world.get_resource_mut::<Monitors>() {
        monitors.monitors = infos;
        monitors.exclusive_unavailable = exclusive_unavailable(os);
        monitors.refreshes += 1;
    }
}

/// The monitor an exclusive window has switched: none while it has given the display back.
fn exclusive_monitor(status: Option<&WindowStatus>) -> Option<usize> {
    let status = status.filter(|s| s.applied_video_mode.is_some() && !s.exclusive_yielded)?;
    status.fullscreen_monitor
}

/// `PostUpdate`, after the window changes: refreshes [`Monitors`] from the primary window when
/// it first appears, after each mode change the window layer passed to the OS, and when a refresh
/// is requested (ADR-10274). Pinned to the main thread like `apply_window_changes`.
pub(crate) fn refresh_monitors(
    _main: NonSendMarker,
    primary: Query<(Entity, Option<&WindowStatus>), With<PrimaryWindow>>,
    handles: Option<Res<WindowHandles>>,
    monitors: Option<ResMut<Monitors>>,
    outputs: Option<ResMut<crate::FullscreenOutputs>>,
    mut last: Local<Option<(Entity, u64)>>,
) {
    let (Some(handles), Some(mut monitors)) = (handles, monitors) else {
        return;
    };
    let Some((entity, status)) = primary.iter().min_by_key(|(entity, _)| *entity) else {
        return;
    };
    let Some(os) = handles.get(entity) else { return };
    let key = (entity, status.map_or(0, |s| s.mode_requests));
    if !monitors.refresh_requested && *last == Some(key) {
        return;
    }
    let _span = tracing::info_span!(target: "regia_platform", "refresh_monitors").entered();
    let listed = enumerate_monitors(os);
    let unavailable = exclusive_unavailable(os);
    let monitors = &mut *monitors;
    if let Some(mut outputs) = outputs {
        let extents = fullscreen_extents(&listed, outputs.fractional());
        outputs.update(
            &monitors.monitors,
            &listed.infos,
            extents,
            exclusive_monitor(status),
        );
    }
    monitors.monitors = listed.infos;
    monitors.exclusive_unavailable = unavailable;
    monitors.refreshes += 1;
    monitors.refresh_requested = false;
    *last = Some(key);
}

/// What an exclusive window does on a focus change (ADR-10274).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusAction {
    /// Leave fullscreen (the OS restores the desktop mode) and minimize.
    Yield,
    /// Restore and enter the exclusive mode again.
    Reenter,
}

/// The pure half of [`exclusive_focus`]: `exclusive` is a window whose exclusive request is in
/// effect, `yielded` one that has given the display back.
fn focus_action(focused: bool, exclusive: bool, yielded: bool) -> Option<FocusAction> {
    match (focused, exclusive, yielded) {
        (false, true, false) => Some(FocusAction::Yield),
        (true, _, true) => Some(FocusAction::Reenter),
        _ => None,
    }
}

/// `PostUpdate`: on Windows, an exclusive window that loses focus (alt-tab, a system dialog)
/// leaves fullscreen, which gives the desktop its own mode back, and minimizes; focus returning
/// restores it and enters the exclusive mode again (ADR-10274). The swapchain follows the size
/// changes as on any resize. Other platforms keep the window as it is
/// ([`exclusive_yields_on_focus_loss`]).
pub(crate) fn exclusive_focus(
    _main: NonSendMarker,
    mut focus: MessageReader<WindowFocused>,
    mut windows: Query<(&Window, &mut WindowStatus)>,
    handles: Option<Res<WindowHandles>>,
) {
    if !exclusive_yields_on_focus_loss(cfg!(windows)) {
        focus.clear();
        return;
    }
    let Some(handles) = handles else {
        focus.clear();
        return;
    };
    for event in focus.read() {
        let Ok((window, mut status)) = windows.get_mut(event.window) else {
            continue;
        };
        let Some(os) = handles.get(event.window) else {
            continue;
        };
        let exclusive =
            status.applied_video_mode.is_some() && matches!(window.mode, WindowMode::ExclusiveFullscreen(_));
        match focus_action(event.focused, exclusive, status.exclusive_yielded) {
            Some(FocusAction::Yield) => {
                tracing::info!(target: "regia_platform", "exclusive window lost focus: giving the display back");
                os.set_fullscreen(None);
                os.set_minimized(true);
                status.exclusive_yielded = true;
                status.exclusive_yields += 1;
            }
            Some(FocusAction::Reenter) => {
                tracing::info!(target: "regia_platform", "exclusive window focused again: entering {:?}", window.mode);
                os.set_minimized(false);
                apply_mode(os, window, &mut status);
            }
            None => {}
        }
    }
}

/// Where [`focus_windows`] sends a focus request: winit's `focus_window` on the app's
/// [`WindowHandles`], a recorder in tests.
pub(crate) trait FocusOs: Resource {
    /// Asks the OS to focus the window of `entity`; false when it has no OS window.
    fn focus(&self, entity: Entity) -> bool;
}

impl FocusOs for WindowHandles {
    fn focus(&self, entity: Entity) -> bool {
        match self.get(entity) {
            Some(window) => {
                window.focus_window();
                true
            }
            None => false,
        }
    }
}

/// `PostUpdate`: passes each [`FocusWindow`] to the OS, once per window per frame (repeated
/// requests in one frame would only repeat the same OS call). A request for an entity without an
/// OS window is dropped.
pub(crate) fn focus_windows<O: FocusOs>(
    _main: NonSendMarker,
    mut requests: MessageReader<FocusWindow>,
    os: Option<Res<O>>,
) {
    let Some(os) = os else {
        requests.clear();
        return;
    };
    let mut done = HashSet::new();
    for request in requests.read() {
        if done.insert(request.window) && !os.focus(request.window) {
            tracing::debug!(target: "regia_platform", window = ?request.window, "focus request for an entity without an OS window");
        }
    }
}

/// The window's own logical size, `(0, 0)` until the OS reports one. It orients a panel the OS
/// reports unrotated (the Steam Deck).
fn current_logical_size(window: &Window) -> (f64, f64) {
    if window.scale_factor.is_finite() && window.scale_factor > 0.0 {
        (
            f64::from(window.physical_size.0) / window.scale_factor,
            f64::from(window.physical_size.1) / window.scale_factor,
        )
    } else {
        (0.0, 0.0)
    }
}

/// Plans a new window's creation size on its first frame ([`plan_creation_size`], ADR-14499):
/// records it as applied, and when it is larger than the monitor requests the clamped size and
/// logs the requested and applied size once. A size that would be refused stays quiet: the window
/// keeps what the OS made of the creation request. Returns `false` when the window's own size is
/// not reported yet, so the plan waits for it (ADR-7979).
fn apply_creation_size(os: &winit::window::Window, window: &Window, status: &mut WindowStatus) -> bool {
    let monitor = status.monitor.map(|m| m.logical_size());
    match plan_creation_size(window.logical_size, monitor, current_logical_size(window)) {
        None => true,
        Some(CreationSize::Keep(size)) => {
            status.applied_logical_size = Some(size);
            true
        }
        Some(CreationSize::Clamp(size)) => {
            tracing::info!(
                target: "regia_platform",
                "window creation size {:?} clamped to {size:?} (monitor {monitor:?})",
                window.logical_size
            );
            let _ = os.request_inner_size(winit::dpi::LogicalSize::new(size.0, size.1));
            status.applied_logical_size = Some(size);
            status.size_requests += 1;
            true
        }
        Some(CreationSize::Unoriented(size)) => {
            status.applied_logical_size = Some(size);
            false
        }
    }
}

/// Passes `window.logical_size`, clamped to the monitor, to the OS, or records why it is refused
/// (ADR-7880). Returns `false` when a monitor was reported but the window's own size was not yet,
/// so the clamp could not be oriented and the request went out unclamped (ADR-7979).
fn apply_size(os: &winit::window::Window, window: &Window, status: &mut WindowStatus) -> bool {
    let current = current_logical_size(window);
    let oriented = status.monitor.is_none() || (current.0 > 0.0 && current.1 > 0.0);
    let monitor = status
        .monitor
        .and_then(|m| crate::window::orient_monitor(m.logical_size(), current));
    match plan_window_size(window.logical_size, monitor, crate::platform::FIXED_WINDOW) {
        Ok(size) => {
            if size != window.logical_size {
                tracing::info!(
                    target: "regia_platform",
                    "window size {:?} clamped to {size:?} (monitor {monitor:?})",
                    window.logical_size
                );
            }
            let _ = os.request_inner_size(winit::dpi::LogicalSize::new(size.0, size.1));
            status.applied_logical_size = Some(size);
            status.size_requests += 1;
        }
        Err(code) => refuse(window, status, code),
    }
    oriented
}

/// Records a refused size or mode request; the OS window keeps what it had.
fn refuse(window: &Window, status: &mut WindowStatus, code: &'static str) {
    tracing::warn!(
        target: "regia_platform",
        "window request refused ({code}): size {:?}, mode {:?}",
        window.logical_size,
        window.mode
    );
    status.refused = Some(WindowRefusal {
        code,
        requested_size: window.logical_size,
        requested_mode: window.mode,
    });
}

/// What the OS is asked for: the component, with a free and visible default cursor while a system
/// overlay holds it ([`CursorRelease`]). The stored snapshot is this view, so letting go differs
/// from it and re-applies the component's own grab, visibility and cursor image.
fn os_view(component: &Window, hold: CursorRelease) -> Window {
    let mut window = component.clone();
    window.cursor_grab = hold.grab(component.cursor_grab);
    window.cursor_visible = hold.visible(component.cursor_visible);
    if hold.0 {
        window.cursor_image = None;
    }
    window
}

/// The cursor calls one frame of [`apply_window_changes`] plans for one window, on its own so the
/// overlay-hold test runs the same decision code the system runs (w9-net-vehicle-steam-z 3).
///
/// `stored` is the snapshot the last applied frame left (on first sight the creation baseline);
/// `changed` is the component's change bit, a hold change, or a first sight. `None` skips the
/// window this frame. A `set_grab` plan re-asks the OS for [`os_view`]'s grab, which differs from
/// `stored` only when the hold or the component moved it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CursorPlan {
    /// `set_cursor_visible` runs, with this value.
    pub set_visible: Option<bool>,
    /// `set_cursor_grab` runs, for `os_view(component, hold).cursor_grab`.
    pub set_grab: bool,
}

/// Decides one window's cursor calls for this frame: the pure half of `apply_window_changes`.
pub(crate) fn plan_cursor_changes(
    component: &Window,
    stored: &Window,
    hold: CursorRelease,
    changed: bool,
) -> Option<CursorPlan> {
    let pending = hold.grab(component.cursor_grab) != stored.cursor_grab;
    if !should_apply_window(false, changed, pending) {
        return None;
    }
    let view = os_view(component, hold);
    Some(CursorPlan {
        set_visible: (view.cursor_visible != stored.cursor_visible).then_some(view.cursor_visible),
        set_grab: pending,
    })
}

/// Drops the last-applied state of windows that are gone (entity despawned or OS window closed),
/// so `apply_window_changes`' map does not grow with every window ever opened. A window that comes
/// back is diffed against its creation baseline again, as on first sight.
fn prune_previous<T>(previous: &mut HashMap<Entity, T>, live: impl Fn(Entity) -> bool) {
    previous.retain(|entity, _| live(*entity));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_edits_diff_against_the_kept_windows_pre_swap_state() {
        let kept = KeptWindowState(Window {
            title: "Menu".into(),
            cursor_grab: CursorGrab::Confined,
            ime_enabled: true,
            ..Window::default()
        });
        let mut wanted = kept.0.clone();
        wanted.title = "Match".into();
        wanted.logical_size = (999.0, 555.0);
        let previous = first_window_state(&wanted, true, Some(&kept));
        assert_eq!(
            previous.title, "Menu",
            "Startup's new title must differ from OS state"
        );
        assert_ne!(previous.logical_size, wanted.logical_size);
        let plan = plan_cursor_changes(&wanted, &previous, CursorRelease::default(), true)
            .expect("the changed window is checked");
        assert!(!plan.set_grab, "a title/size edit must not reapply the kept grab");
        assert!(previous.ime_enabled, "the carried IME state is already applied");
    }

    /// ADR-10753: a window that is the screen (iOS, Android) asks winit for no size, so the UIKit
    /// window keeps the screen's bounds; a desktop window asks for its logical size.
    #[test]
    fn fixed_window_requests_no_inner_size() {
        let window = Window::default();
        assert!(window_attributes_for(&window, true, None).inner_size.is_none());
        assert_eq!(
            window_attributes_for(&window, false, None).inner_size,
            Some(winit::dpi::LogicalSize::new(window.logical_size.0, window.logical_size.1).into())
        );
        assert_eq!(
            window_attributes(&window, &no_monitors()).0.inner_size.is_none(),
            cfg!(any(target_os = "android", target_os = "ios"))
        );
    }

    /// `apply_window_changes` calls winit window setters, which on Windows post to the event-loop
    /// thread and block when called off it. The `NonSendMarker` param must therefore pin the system
    /// to the main thread — otherwise a task-pool thread would deadlock against `App::update`.
    #[test]
    fn apply_window_changes_is_pinned_to_the_main_thread() {
        let mut world = World::new();
        let mut system = IntoSystem::into_system(apply_window_changes);
        system.initialize(&mut world);
        assert!(
            !system.is_send(),
            "apply_window_changes must carry NonSendMarker so it runs on the main thread"
        );
    }

    /// ADR-10274: an exclusive window opens borderless, so its baseline must read borderless or
    /// the first frame would never apply the exclusive switch.
    #[test]
    fn an_exclusive_window_starts_from_a_borderless_baseline() {
        let wanted = Window {
            mode: WindowMode::ExclusiveFullscreen(crate::VideoModeRequest {
                size: Some((1920, 1080)),
                ..Default::default()
            }),
            ..Window::default()
        };
        let base = creation_baseline(&wanted, created_mode(wanted.mode, true));
        assert_eq!(base.mode, WindowMode::BorderlessFullscreen);
        assert_ne!(base.mode, wanted.mode, "the first frame sees a mode change");
        // Windowed and borderless windows keep their mode in the baseline.
        let borderless = Window {
            mode: WindowMode::BorderlessFullscreen,
            ..Window::default()
        };
        assert_eq!(
            creation_baseline(&borderless, created_mode(borderless.mode, true)).mode,
            WindowMode::BorderlessFullscreen
        );
        assert_eq!(created_mode(WindowMode::Windowed, true), WindowMode::Windowed);
    }

    fn no_monitors() -> ListedMonitors {
        list_monitors(std::iter::empty(), None, None)
    }

    /// With no monitor listed a fullscreen window opens windowed, never `Borderless(None)` (which
    /// leaves the output to the compositor), and its baseline is windowed so the first frame asks
    /// for fullscreen again once a monitor shows up.
    #[test]
    fn a_fullscreen_window_with_no_monitor_opens_windowed() {
        for mode in [
            WindowMode::BorderlessFullscreen,
            WindowMode::ExclusiveFullscreen(crate::VideoModeRequest::default()),
        ] {
            for monitor in [None, Some(MonitorSelector::ByName("B".into()))] {
                let wanted = Window {
                    mode,
                    monitor: monitor.clone(),
                    ..Window::default()
                };
                let (attrs, on) = window_attributes(&wanted, &no_monitors());
                assert!(attrs.fullscreen.is_none(), "{mode:?} {monitor:?}");
                assert_eq!(on, None);
                assert_eq!(
                    creation_baseline(&wanted, created_mode(wanted.mode, on.is_some())).mode,
                    WindowMode::Windowed
                );
            }
        }
    }

    /// The creation monitor follows the exclusive request's index, else the selector, else the
    /// primary (nothing is current before the window exists).
    #[test]
    fn the_creation_monitor_follows_the_selector() {
        let info = |name: &str, primary: bool| MonitorInfo {
            name: Some(name.into()),
            physical_size: (1920, 1080),
            primary,
            ..MonitorInfo::default()
        };
        let monitors = ListedMonitors {
            infos: vec![info("A", false), info("B", true), info("C", false)],
            handles: Vec::new(),
            modes: Vec::new(),
            current: None,
        };
        let at = |mode, monitor| {
            creation_monitor(
                &Window {
                    mode,
                    monitor,
                    ..Window::default()
                },
                &monitors,
            )
        };
        let borderless = WindowMode::BorderlessFullscreen;
        assert_eq!(at(WindowMode::Windowed, Some(MonitorSelector::Primary)), None);
        assert_eq!(at(borderless, None), Some(1));
        assert_eq!(at(borderless, Some(MonitorSelector::ByName("C".into()))), Some(2));
        assert_eq!(at(borderless, Some(MonitorSelector::ByIndex(0))), Some(0));
        assert_eq!(at(borderless, Some(MonitorSelector::ByName("Z".into()))), Some(1));
        let exclusive = WindowMode::ExclusiveFullscreen(crate::VideoModeRequest {
            monitor: Some(2),
            ..Default::default()
        });
        assert_eq!(at(exclusive, Some(MonitorSelector::ByIndex(0))), Some(2));
        // Without handles (this list has none) the window opens windowed.
        let wanted = Window {
            mode: borderless,
            ..Window::default()
        };
        assert_eq!(window_attributes(&wanted, &monitors).1, None);
    }

    #[test]
    fn exclusive_availability_is_classified_per_connection() {
        assert_eq!(classify_exclusive(false, false), None);
        assert_eq!(
            classify_exclusive(false, true),
            Some(EXCLUSIVE_UNAVAILABLE_WAYLAND)
        );
        assert_eq!(
            classify_exclusive(true, false),
            Some(EXCLUSIVE_UNAVAILABLE_FIXED_WINDOW)
        );
        assert_eq!(
            classify_exclusive(true, true),
            Some(EXCLUSIVE_UNAVAILABLE_FIXED_WINDOW)
        );
        for code in [
            EXCLUSIVE_UNAVAILABLE_WAYLAND,
            EXCLUSIVE_UNAVAILABLE_FIXED_WINDOW,
            crate::EXCLUSIVE_NO_MONITOR,
            crate::EXCLUSIVE_NO_VIDEO_MODES,
            crate::EXCLUSIVE_MODE_REFUSED,
            crate::MONITOR_NOT_FOUND,
            FULLSCREEN_NO_MONITOR,
        ] {
            assert_ne!(fallback_reason(code), "using borderless fullscreen", "{code}");
        }
    }

    /// ADR-10274: winit 0.30.13 asserts that `ChangeDisplaySettingsExW` succeeds, so a mode the OS
    /// refuses (a session without the display) would panic inside winit. A refused test result
    /// stays borderless with its code.
    #[test]
    fn a_mode_the_os_refuses_stays_borderless_with_its_code() {
        assert_eq!(exclusive_outcome(Some(Ok(()))), Ok(()));
        // DISP_CHANGE_FAILED (-1), DISP_CHANGE_BADMODE (-2), DISP_CHANGE_RESTART (1).
        for result in [-1, -2, 1] {
            assert_eq!(
                exclusive_outcome(Some(Err(result))),
                Err(crate::EXCLUSIVE_MODE_REFUSED),
                "{result}"
            );
        }
        assert_eq!(exclusive_outcome(None), Err(crate::EXCLUSIVE_NO_VIDEO_MODES));
    }

    /// ADR-10274: an exclusive window yields once on focus loss and re-enters once on focus
    /// gain; borderless and windowed windows are left alone, and repeated events do nothing.
    #[test]
    fn an_exclusive_window_yields_and_reenters_once_per_focus_change() {
        assert_eq!(focus_action(false, true, false), Some(FocusAction::Yield));
        assert_eq!(focus_action(false, true, true), None, "already yielded");
        assert_eq!(focus_action(true, true, true), Some(FocusAction::Reenter));
        assert_eq!(focus_action(true, true, false), None, "focused and in exclusive");
        assert_eq!(focus_action(false, false, false), None, "borderless or windowed");
        assert_eq!(focus_action(true, false, false), None);
        // A window that yielded and then left exclusive (the game switched to windowed while
        // minimized) still restores on focus; `apply_mode` applies whatever mode it has now.
        assert_eq!(focus_action(true, false, true), Some(FocusAction::Reenter));
    }

    #[test]
    fn monitor_systems_are_pinned_to_the_main_thread() {
        let mut world = World::new();
        let mut refresh = IntoSystem::into_system(refresh_monitors);
        refresh.initialize(&mut world);
        assert!(!refresh.is_send());
        world.init_resource::<Messages<WindowFocused>>();
        let mut focus = IntoSystem::into_system(exclusive_focus);
        focus.initialize(&mut world);
        assert!(!focus.is_send());
    }

    /// Records the entities `focus_windows` asks the OS to focus.
    #[derive(Resource, Default)]
    struct FocusRecorder(std::sync::Mutex<Vec<Entity>>);

    impl FocusOs for FocusRecorder {
        fn focus(&self, entity: Entity) -> bool {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(entity);
            true
        }
    }

    /// One `FocusWindow` makes one OS focus call for its window; requests repeated in one frame
    /// make one call, and a frame without requests makes none.
    #[test]
    fn a_focus_window_request_focuses_the_os_window_once() {
        let mut world = World::new();
        world.init_resource::<Messages<FocusWindow>>();
        world.init_resource::<FocusRecorder>();
        let mut system = IntoSystem::into_system(focus_windows::<FocusRecorder>);
        system.initialize(&mut world);
        assert!(!system.is_send(), "winit window calls stay on the main thread");
        let a = world.spawn_empty().id();
        let b = world.spawn_empty().id();
        world.write_message(FocusWindow { window: a });
        system.run((), &mut world).expect("focus system runs");
        let calls = |world: &World| {
            world
                .resource::<FocusRecorder>()
                .0
                .lock()
                .map(|c| c.clone())
                .unwrap_or_default()
        };
        assert_eq!(calls(&world), vec![a]);
        system.run((), &mut world).expect("focus system runs");
        assert_eq!(calls(&world), vec![a], "a read request is not repeated");
        world.write_message(FocusWindow { window: b });
        world.write_message(FocusWindow { window: b });
        system.run((), &mut world).expect("focus system runs");
        assert_eq!(calls(&world), vec![a, b], "one call per window per frame");
    }

    #[test]
    fn creation_baseline_differs_in_cursor_grab_and_ime_only() {
        let wanted = Window {
            cursor_visible: false,
            cursor_grab: CursorGrab::Locked,
            ime_enabled: true,
            ..Window::default()
        };
        let base = creation_baseline(&wanted, created_mode(wanted.mode, true));
        assert!(base.cursor_visible);
        assert_eq!(base.cursor_grab, CursorGrab::None);
        assert!(!base.ime_enabled);
        assert_eq!(base.title, wanted.title);
        assert_eq!(base.logical_size, wanted.logical_size);
        assert_eq!(base.mode, wanted.mode);
    }

    #[test]
    fn grab_fallback_log_records_each_fallback_once() {
        let mut logged = GrabFallbackLog::default();
        let locked_fallback = crate::cursor_grab::resolve_cursor_grab(
            CursorGrab::Locked,
            crate::cursor_grab::CursorGrabBackend::X11,
            |_| Ok(()),
        )
        .expect("x11 fallback");
        logged.note(locked_fallback);
        assert!(logged.locked_as_confined);
        assert!(!logged.confined_as_locked);

        let confined_fallback = crate::cursor_grab::resolve_cursor_grab(
            CursorGrab::Confined,
            crate::cursor_grab::CursorGrabBackend::MacOs,
            |_| Ok(()),
        )
        .expect("macos fallback");
        logged.note(confined_fallback);
        assert!(logged.confined_as_locked);
    }

    /// A refused grab must not be stored as applied. The component is not written again, so the
    /// next frame retries only because the stored grab is still the old one.
    #[test]
    fn failed_cursor_grab_does_not_advance_and_is_retried() {
        let requested = Window {
            title: "Game".into(),
            cursor_grab: CursorGrab::Locked,
            ..Window::default()
        };
        let previous = creation_baseline(&requested, created_mode(requested.mode, true));
        assert_eq!(previous.cursor_grab, CursorGrab::None);
        assert!(should_apply_window(true, true, true));

        let stored = applied_window(&requested, previous.cursor_grab, false);
        assert_eq!(
            stored.cursor_grab,
            CursorGrab::None,
            "a failed grab must stay pending"
        );
        assert_eq!(stored.title, "Game", "other fields are still recorded");

        let pending = requested.cursor_grab != stored.cursor_grab;
        assert!(
            should_apply_window(false, false, pending),
            "the next frame must retry while the component is unchanged"
        );

        let stored = applied_window(&requested, stored.cursor_grab, true);
        assert_eq!(stored.cursor_grab, CursorGrab::Locked);
        assert!(!should_apply_window(
            false,
            false,
            requested.cursor_grab != stored.cursor_grab
        ));
    }

    /// Winit's `NotSupported` means the platform has no cursor grab at all (Android).
    /// That refusal is final: recording it as applied stops a game that writes `Window` every
    /// frame from re-calling the OS and re-logging the warning every frame. A transient `Os`
    /// failure keeps the previous grab so a later change retries it.
    #[test]
    fn a_final_grab_refusal_is_recorded_and_not_retried() {
        // `ExternalError::NotSupported`'s payload cannot be constructed outside winit, so the
        // refusal classification itself is not unit-testable; the behavior it gates is: a final
        // refusal records the request (no pending state), a transient one stays pending.
        let requested = Window {
            cursor_grab: CursorGrab::Locked,
            ..Window::default()
        };
        let stored = applied_window(&requested, CursorGrab::None, true);
        assert_eq!(
            stored.cursor_grab,
            CursorGrab::Locked,
            "a final refusal (winit NotSupported, e.g. Android) records the request: no retry"
        );
        assert!(
            !should_apply_window(false, false, requested.cursor_grab != stored.cursor_grab),
            "the next frame must not retry a final refusal"
        );
        let retried = applied_window(&requested, CursorGrab::None, false);
        assert_eq!(
            retried.cursor_grab,
            CursorGrab::None,
            "a transient failure stays pending for the next change"
        );
        assert!(
            should_apply_window(false, false, requested.cursor_grab != retried.cursor_grab),
            "a transient failure is retried while the component is unchanged"
        );
    }

    /// ADR-7349: while a system overlay holds the cursor, a game that writes `Locked` every frame
    /// (or re-grabs on a focus change) makes no grab call; the hold releases the grab once and
    /// letting go applies the game's current wish once. This drives the frame decision the system
    /// itself runs (`plan_cursor_changes` + `os_view` + `applied_window`; the system needs a winit
    /// window only to *make* the calls), so a break in that code fails here
    /// (w9-net-vehicle-steam-z 3).
    #[test]
    fn a_cursor_hold_releases_once_blocks_regrabs_and_restores_once() {
        fn frame(
            component: &Window,
            stored: &mut Window,
            hold: CursorRelease,
            changed: bool,
            hold_changed: bool,
            grabs: &mut Vec<CursorGrab>,
            shows: &mut Vec<bool>,
        ) {
            let Some(plan) = plan_cursor_changes(component, stored, hold, changed || hold_changed) else {
                return;
            };
            if let Some(visible) = plan.set_visible {
                shows.push(visible);
            }
            if plan.set_grab {
                grabs.push(os_view(component, hold).cursor_grab);
            }
            *stored = applied_window(&os_view(component, hold), stored.cursor_grab, true);
        }
        let game = Window {
            cursor_grab: CursorGrab::Locked,
            cursor_visible: false,
            ..Window::default()
        };
        // The game's grab is applied before the overlay.
        let mut stored = game.clone();
        let (mut grabs, mut shows) = (Vec::new(), Vec::new());
        let held = CursorRelease(true);
        // Overlay opens: one release.
        frame(&game, &mut stored, held, false, true, &mut grabs, &mut shows);
        assert_eq!(grabs, [CursorGrab::None]);
        assert_eq!(shows, [true]);
        // The game re-writes its grab every frame and on focus churn: nothing reaches the OS.
        for _ in 0..10 {
            frame(&game, &mut stored, held, true, false, &mut grabs, &mut shows);
        }
        assert_eq!(grabs, [CursorGrab::None], "no grab call while the hold is on");
        assert_eq!(shows, [true]);
        // The game changes its mind while held (menu: free cursor); still nothing reaches the OS.
        let menu = Window {
            cursor_grab: CursorGrab::Confined,
            ..game.clone()
        };
        frame(&menu, &mut stored, held, true, false, &mut grabs, &mut shows);
        assert_eq!(grabs, [CursorGrab::None]);
        // Overlay closes: the game's current wish, once.
        frame(
            &menu,
            &mut stored,
            CursorRelease(false),
            false,
            true,
            &mut grabs,
            &mut shows,
        );
        assert_eq!(grabs, [CursorGrab::None, CursorGrab::Confined]);
        assert_eq!(shows, [true, false]);
        frame(
            &menu,
            &mut stored,
            CursorRelease(false),
            true,
            false,
            &mut grabs,
            &mut shows,
        );
        assert_eq!(grabs.len(), 2, "no repeat after the restore");
        // A game with a free, visible cursor never sees a grab call from the hold at all.
        let free = Window::default();
        let mut stored = free.clone();
        let (mut grabs, mut shows) = (Vec::new(), Vec::new());
        frame(&free, &mut stored, held, false, true, &mut grabs, &mut shows);
        frame(
            &free,
            &mut stored,
            CursorRelease(false),
            false,
            true,
            &mut grabs,
            &mut shows,
        );
        assert!(grabs.is_empty() && shows.is_empty(), "{grabs:?} {shows:?}");
        // w9-net-vehicle-steam-z 3: a window whose cursor is hidden but not grabbed (a gamepad
        // game): the overlay still gets its visible cursor — one show call, never a grab call —
        // and letting go hides the cursor again.
        let hidden = Window {
            cursor_visible: false,
            ..Window::default()
        };
        assert_eq!(hidden.cursor_grab, CursorGrab::None);
        let mut stored = hidden.clone();
        let (mut grabs, mut shows) = (Vec::new(), Vec::new());
        frame(&hidden, &mut stored, held, false, true, &mut grabs, &mut shows);
        assert_eq!(shows, [true], "the overlay shows the hidden cursor");
        assert!(grabs.is_empty(), "an ungrabbed window makes no grab call");
        frame(
            &hidden,
            &mut stored,
            CursorRelease(false),
            false,
            true,
            &mut grabs,
            &mut shows,
        );
        assert_eq!(shows, [true, false], "letting go hides it again");
        assert!(grabs.is_empty(), "never a grab call: {grabs:?}");
    }

    #[test]
    fn closed_windows_leave_the_applied_state_map() {
        let mut world = World::new();
        let kept = world.spawn_empty().id();
        let closed = world.spawn_empty().id();
        let mut previous: HashMap<Entity, Window> = HashMap::new();
        previous.insert(kept, Window::default());
        previous.insert(closed, Window::default());
        prune_previous(&mut previous, |entity| entity == kept);
        assert_eq!(previous.len(), 1);
        assert!(previous.contains_key(&kept));
    }
}
