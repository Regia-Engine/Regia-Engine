// SPDX-License-Identifier: MPL-2.0
//! Controls the actual cpal WebAudio context. Non-atomic browser build only.

/// Observed state of one WebAudio output generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebAudioState {
    /// Suspended, including autoplay policy or explicit lifecycle suspension.
    Locked,
    /// The context is running; this alone does not establish audible output.
    Running,
    /// The output was closed. Reacquire a handle after an output rebuild.
    Closed,
    /// A future/unknown browser context state.
    Unknown,
}

/// Control of one mixer output's browser context, never a separate DOM audio player.
/// Keep it on the browser thread; it is deliberately not a Send/Sync ECS resource.
#[derive(Clone)]
pub struct WebAudioControl {
    context: web_sys::AudioContext,
}

impl WebAudioControl {
    pub(crate) fn new(context: web_sys::AudioContext) -> Self {
        Self { context }
    }

    /// Queries browser state; no promise success or output is assumed.
    #[must_use]
    pub fn state(&self) -> WebAudioState {
        match self.context.state() {
            web_sys::AudioContextState::Suspended => WebAudioState::Locked,
            web_sys::AudioContextState::Running => WebAudioState::Running,
            web_sys::AudioContextState::Closed => WebAudioState::Closed,
            _ => WebAudioState::Unknown,
        }
    }

    /// The actual context's output sample rate in Hz.
    #[must_use]
    pub fn sample_rate(&self) -> f32 {
        self.context.sample_rate()
    }

    /// Requests resume synchronously in the caller's user-activation scope.
    /// Await the returned Promise and query state; denial must remain visible/retryable.
    /// A synthetic event must not be represented as trusted activation.
    pub fn request_resume(&self) -> Result<js_sys::Promise, wasm_bindgen::JsValue> {
        self.context.resume()
    }

    /// Requests suspension for the current context and returns the browser's actual Promise.
    pub fn request_suspend(&self) -> Result<js_sys::Promise, wasm_bindgen::JsValue> {
        self.context.suspend()
    }
}

// ------------------------------------------------------ trusted activation glue (ADR-11330)

use std::cell::RefCell;
use std::rc::Rc;

use regia_app::{App, Plugin, PostUpdate, PostUpdateSet, Update};
use regia_ecs::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;

use crate::web_unlock::{ActivationKind, ActivationRefusal, AudioUnlock, UnlockAction, UnlockPhase};
use crate::{Audio, AudioUnlockStatus};

impl WebAudioControl {
    /// The mixer output's actual browser context, for read-only diagnostics such as an explicit,
    /// opt-in capture tap (ADR-11330). Resume and suspend through this control, never close the
    /// context or replace its destination for playback: the mixer owns both.
    #[must_use]
    pub fn context(&self) -> &web_sys::AudioContext {
        &self.context
    }
}

/// Label of the enable-sound control while locked (US English, spec 141 § 6).
pub const ENABLE_SOUND_LABEL: &str = "Enable sound";
/// Label of the enable-sound control after the browser refused a resume.
pub const RETRY_SOUND_LABEL: &str = "Sound is blocked by the browser. Select to try again";

struct Shared {
    unlock: AudioUnlock,
    control: Option<WebAudioControl>,
    button: Option<web_sys::HtmlButtonElement>,
}

type Listener = Closure<dyn FnMut(web_sys::Event)>;

/// Drives [`AudioUnlock`] from the page: trusted key/pointer gestures resume the actual mixer
/// context inside their own event callbacks, a synthetic event is refused, the settled `resume()`
/// promise and the context's `statechange` are fed back, page hide/show suspends and resumes, and
/// an accessible `<button>` offers Enable sound / retry while locked. Browser thread only; the
/// [`WebAudioUnlockPlugin`] keeps it as a non-send resource and syncs [`Audio`] each frame.
pub struct WebAudioUnlocker {
    shared: Rc<RefCell<Shared>>,
    listeners: Vec<(web_sys::EventTarget, &'static str, bool, Listener)>,
    state_listener: Option<(web_sys::EventTarget, Listener)>,
    state_listener_enabled: bool,
    generation: u64,
}

fn same_context(control: Option<&WebAudioControl>, context: &web_sys::AudioContext) -> bool {
    control.is_some_and(|c| js_sys::Object::is(c.context().as_ref(), context.as_ref()))
}

fn drop_closed_control(state: &mut Shared) {
    if state
        .control
        .as_ref()
        .is_none_or(|c| c.state() == WebAudioState::Closed)
    {
        state.control = None;
        state.unlock.on_output_lost();
    }
}

fn refresh_button(shared: &Rc<RefCell<Shared>>) {
    let state = shared.borrow();
    let Some(button) = state.button.as_ref() else {
        return;
    };
    let phase = state.unlock.phase();
    button.set_hidden(!state.unlock.audio_locked() || phase == UnlockPhase::Hidden);
    let label = if phase == UnlockPhase::Denied {
        RETRY_SOUND_LABEL
    } else {
        ENABLE_SOUND_LABEL
    };
    button.set_text_content(Some(label));
    // Failing to set an attribute leaves the visible text, which is also the accessible name.
    let _ = button.set_attribute("aria-label", label);
    let _ = button.set_attribute("data-regia-audio-phase", phase.as_str());
}

/// Calls `resume()` now (synchronously, so a gesture's activation scope applies) and feeds the
/// settled promise back as `attempt`. A closed or replaced context never records a denial.
fn perform(shared: &Rc<RefCell<Shared>>, action: UnlockAction) {
    match action {
        UnlockAction::RequestResume { attempt } => {
            let control = shared
                .borrow()
                .control
                .as_ref()
                .filter(|c| c.state() != WebAudioState::Closed)
                .cloned();
            let Some(control) = control else {
                let next = {
                    let mut state = shared.borrow_mut();
                    state.control = None;
                    state.unlock.on_output_lost()
                };
                perform(shared, next);
                return;
            };
            let promise = control.request_resume();
            match promise {
                Ok(promise) => {
                    let shared = Rc::clone(shared);
                    let context = control.context().clone();
                    wasm_bindgen_futures::spawn_local(async move {
                        let settled = wasm_bindgen_futures::JsFuture::from(promise).await;
                        let closed = context.state() == web_sys::AudioContextState::Closed;
                        let next = {
                            let mut state = shared.borrow_mut();
                            let same = same_context(state.control.as_ref(), &context);
                            if closed && same {
                                state.control = None;
                                state.unlock.on_output_lost();
                            }
                            let now_running = same
                                && !closed
                                && settled.is_ok()
                                && context.state() == web_sys::AudioContextState::Running;
                            let next = state.unlock.on_resume_settled(attempt, now_running);
                            if same && !closed && !now_running {
                                tracing::info!(target: "regia_audio", attempt, "web audio resume refused");
                            }
                            next
                        };
                        perform(&shared, next);
                    });
                }
                Err(_) => {
                    let closed = control.state() == WebAudioState::Closed;
                    let next = {
                        let mut state = shared.borrow_mut();
                        if closed && same_context(state.control.as_ref(), control.context()) {
                            state.control = None;
                            state.unlock.on_output_lost();
                        }
                        state.unlock.on_resume_settled(attempt, false)
                    };
                    perform(shared, next);
                }
            }
        }
        UnlockAction::RequestSuspend => {
            // A refused suspend leaves the context to the browser; the phase already says hidden.
            let control = shared
                .borrow()
                .control
                .as_ref()
                .filter(|c| c.state() != WebAudioState::Closed)
                .cloned();
            if let Some(control) = control {
                let _ = control.request_suspend();
            }
        }
        UnlockAction::NeedGesture | UnlockAction::None => {}
    }
    refresh_button(shared);
}

fn on_activation_event(
    shared: &Rc<RefCell<Shared>>,
    kind: ActivationKind,
) -> Result<UnlockAction, ActivationRefusal> {
    let result = {
        let mut state = shared.borrow_mut();
        drop_closed_control(&mut state);
        state.unlock.on_activation(kind)
    };
    if let Ok(action) = result {
        perform(shared, action);
    }
    result
}

fn on_visibility_event(shared: &Rc<RefCell<Shared>>, hidden: bool) {
    let next = {
        let mut state = shared.borrow_mut();
        drop_closed_control(&mut state);
        state.unlock.on_visibility(hidden)
    };
    perform(shared, next);
}

impl WebAudioUnlocker {
    /// A locked unlocker for the mixer output `control` (from [`Audio::web_audio_control`]).
    #[must_use]
    pub fn new(control: WebAudioControl) -> Self {
        let mut unlock = AudioUnlock::new();
        let control = if control.state() == WebAudioState::Closed {
            unlock.on_output_lost();
            None
        } else {
            Some(control)
        };
        Self {
            shared: Rc::new(RefCell::new(Shared {
                unlock,
                control,
                button: None,
            })),
            listeners: Vec::new(),
            state_listener: None,
            state_listener_enabled: false,
            generation: 0,
        }
    }

    /// Feeds one gesture into the state machine and performs the resulting action. The browser
    /// listeners call this with `event.isTrusted`; it is public so tests and hosts can prove that
    /// [`ActivationKind::Synthetic`] is refused. Call it only from inside the gesture's callback.
    pub fn activate(&self, kind: ActivationKind) -> Result<UnlockAction, ActivationRefusal> {
        on_activation_event(&self.shared, kind)
    }

    /// A copy of the current state machine.
    #[must_use]
    pub fn unlock(&self) -> AudioUnlock {
        self.shared.borrow().unlock.clone()
    }

    fn listen(
        &mut self,
        target: &web_sys::EventTarget,
        kind: &'static str,
        capture: bool,
        handler: impl FnMut(web_sys::Event) + 'static,
    ) -> Result<(), wasm_bindgen::JsValue> {
        let closure: Listener = Closure::new(handler);
        let options = web_sys::AddEventListenerOptions::new();
        options.set_capture(capture);
        target.add_event_listener_with_callback_and_add_event_listener_options(
            kind,
            closure.as_ref().unchecked_ref(),
            &options,
        )?;
        self.listeners.push((target.clone(), kind, capture, closure));
        Ok(())
    }

    fn detach_state_listener(&mut self) {
        if let Some((target, closure)) = self.state_listener.take() {
            let _ = target.remove_event_listener_with_callback_and_bool(
                "statechange",
                closure.as_ref().unchecked_ref(),
                false,
            );
        }
    }

    fn attach_state_listener(&mut self) -> Result<(), wasm_bindgen::JsValue> {
        self.detach_state_listener();
        let Some(context) = self
            .shared
            .borrow()
            .control
            .as_ref()
            .filter(|c| c.state() != WebAudioState::Closed)
            .map(|c| c.context().clone())
        else {
            return Ok(());
        };
        let target: web_sys::EventTarget = context.clone().into();
        let shared = Rc::clone(&self.shared);
        let closure: Listener = Closure::new(move |_event: web_sys::Event| {
            let ctx_state = context.state();
            let next = {
                let mut state = shared.borrow_mut();
                if !same_context(state.control.as_ref(), &context) {
                    return;
                }
                match ctx_state {
                    web_sys::AudioContextState::Closed => {
                        state.control = None;
                        state.unlock.on_output_lost()
                    }
                    web_sys::AudioContextState::Running => state.unlock.on_context_state(true),
                    _ => state.unlock.on_context_state(false),
                }
            };
            perform(&shared, next);
        });
        let options = web_sys::AddEventListenerOptions::new();
        options.set_capture(false);
        target.add_event_listener_with_callback_and_add_event_listener_options(
            "statechange",
            closure.as_ref().unchecked_ref(),
            &options,
        )?;
        self.state_listener = Some((target, closure));
        Ok(())
    }

    /// Listens for key and pointer presses on `target` (capture phase; the window or the game's
    /// container). Each trusted press while locked resumes the mixer in that event's scope.
    pub fn install_gesture_listeners(
        &mut self,
        target: &web_sys::EventTarget,
    ) -> Result<(), wasm_bindgen::JsValue> {
        for kind in ["pointerdown", "keydown", "touchend"] {
            let shared = Rc::clone(&self.shared);
            self.listen(target, kind, true, move |event: web_sys::Event| {
                let kind = if event.is_trusted() {
                    ActivationKind::Trusted
                } else {
                    ActivationKind::Synthetic
                };
                let _ = on_activation_event(&shared, kind);
            })?;
        }
        Ok(())
    }

    /// Suspends on `visibilitychange` to hidden and on `pagehide`; resumes on visible/`pageshow`
    /// only when the user enabled sound before, otherwise shows the control again.
    pub fn install_visibility(&mut self, document: &web_sys::Document) -> Result<(), wasm_bindgen::JsValue> {
        let doc = document.clone();
        let shared = Rc::clone(&self.shared);
        self.listen(document, "visibilitychange", false, move |_| {
            on_visibility_event(&shared, doc.hidden());
        })?;
        if let Some(window) = web_sys::window() {
            for (kind, hidden) in [("pagehide", true), ("pageshow", false)] {
                let shared = Rc::clone(&self.shared);
                self.listen(&window, kind, false, move |_| {
                    on_visibility_event(&shared, hidden);
                })?;
            }
        }
        Ok(())
    }

    /// Feeds the context's own `statechange` (an interruption, or the browser resuming it).
    /// Reattaches automatically when [`Self::sync`] acquires a rebuilt mixer context.
    pub fn install_state_listener(&mut self) -> Result<(), wasm_bindgen::JsValue> {
        self.state_listener_enabled = true;
        self.attach_state_listener()
    }

    /// Creates the accessible enable-sound `<button>` under `parent`: keyboard-focusable, labeled,
    /// hidden while sound runs, relabeled for retry after a denial. Its click is a trusted gesture.
    pub fn install_enable_sound_button(
        &mut self,
        document: &web_sys::Document,
        parent: &web_sys::Element,
    ) -> Result<web_sys::HtmlButtonElement, wasm_bindgen::JsValue> {
        let button: web_sys::HtmlButtonElement = document.create_element("button")?.dyn_into()?;
        button.set_type("button");
        button.set_class_name("regia-enable-sound");
        parent.append_child(&button)?;
        let shared = Rc::clone(&self.shared);
        self.listen(&button, "click", false, move |event: web_sys::Event| {
            let kind = if event.is_trusted() {
                ActivationKind::Trusted
            } else {
                ActivationKind::Synthetic
            };
            let _ = on_activation_event(&shared, kind);
        })?;
        self.shared.borrow_mut().button = Some(button.clone());
        refresh_button(&self.shared);
        Ok(button)
    }

    /// Applies the state to `audio` (holds one-shots while locked) and writes `status`.
    /// When the mixer output was torn down or rebuilt, detaches the old `statechange` listener,
    /// reattaches to the replacement context, invalidates dead-context attempts and performs any
    /// deferred permitted auto-resume.
    pub fn sync(&mut self, audio: &mut Audio, status: &mut AudioUnlockStatus) {
        let generation = audio.output_generation();
        let control_closed_or_stale_listener = {
            let state = self.shared.borrow();
            state
                .control
                .as_ref()
                .is_some_and(|c| c.state() == WebAudioState::Closed)
                || (state.control.is_none() && self.state_listener.is_some())
        };
        if generation != self.generation || control_closed_or_stale_listener {
            self.generation = generation;
            match audio.web_audio_control() {
                Some(new_control) if new_control.state() != WebAudioState::Closed => {
                    let same = same_context(self.shared.borrow().control.as_ref(), new_control.context());
                    if !same {
                        self.detach_state_listener();
                        let new_running = new_control.state() == WebAudioState::Running;
                        let next = {
                            let mut state = self.shared.borrow_mut();
                            state.control = Some(new_control);
                            state.unlock.on_output_replaced(new_running)
                        };
                        if self.state_listener_enabled
                            && let Err(error) = self.attach_state_listener()
                        {
                            tracing::warn!(
                                target: "regia_audio",
                                "web audio statechange listener not reattached: {error:?}"
                            );
                        }
                        perform(&self.shared, next);
                    }
                }
                _ => {
                    self.detach_state_listener();
                    let next = {
                        let mut state = self.shared.borrow_mut();
                        state.control = None;
                        state.unlock.on_output_lost()
                    };
                    perform(&self.shared, next);
                }
            }
        }
        let state = self.shared.borrow();
        audio.set_activation_locked(state.unlock.audio_locked());
        let rate = state
            .control
            .as_ref()
            .filter(|c| c.state() != WebAudioState::Closed)
            .map(WebAudioControl::sample_rate)
            .filter(|r| r.is_finite() && *r > 0.0)
            .map(|r| r.round() as u32);
        *status = state
            .unlock
            .status(rate, audio.held_one_shots(), audio.discarded_held_one_shots());
    }
}

impl Drop for WebAudioUnlocker {
    fn drop(&mut self) {
        self.detach_state_listener();
        for (target, kind, capture, closure) in self.listeners.drain(..) {
            // Removing a listener cannot meaningfully fail; the closure is freed either way.
            let _ = target.remove_event_listener_with_callback_and_bool(
                kind,
                closure.as_ref().unchecked_ref(),
                capture,
            );
        }
    }
}

/// Installs the browser audio unlock (spec 141 § 6, ADR-11330) after [`crate::AudioPlugin`]:
/// gesture listeners on the window (capture), visibility hooks, the context `statechange`, and,
/// when `button_parent_id` names an element, the accessible enable-sound button inside it. A
/// headless or offline mixer (no WebAudio context) leaves [`AudioUnlockStatus`] at its default.
#[derive(Debug, Clone, Default)]
pub struct WebAudioUnlockPlugin {
    /// Id of the element that receives the enable-sound button; `None` for a game that draws its
    /// own control and calls [`WebAudioUnlocker::activate`] from its trusted event handler.
    pub button_parent_id: Option<String>,
}

impl Plugin for WebAudioUnlockPlugin {
    fn build(&self, app: &mut App) {
        let control = app
            .world_mut()
            .get_resource_mut::<Audio>()
            .and_then(|mut audio| audio.web_audio_control());
        let Some(control) = control else {
            tracing::warn!(target: "regia_audio", "web audio unlock: no WebAudio mixer output (headless or offline)");
            return;
        };
        let mut unlocker = WebAudioUnlocker::new(control);
        let installed = (|| -> Result<(), wasm_bindgen::JsValue> {
            let window = web_sys::window().ok_or_else(|| wasm_bindgen::JsValue::from_str("no window"))?;
            let document = window
                .document()
                .ok_or_else(|| wasm_bindgen::JsValue::from_str("no document"))?;
            unlocker.install_gesture_listeners(&window)?;
            unlocker.install_visibility(&document)?;
            unlocker.install_state_listener()?;
            if let Some(id) = self.button_parent_id.as_deref() {
                let parent = document
                    .get_element_by_id(id)
                    .ok_or_else(|| wasm_bindgen::JsValue::from_str("enable-sound parent missing"))?;
                unlocker.install_enable_sound_button(&document, &parent)?;
            }
            Ok(())
        })();
        if let Err(error) = installed {
            tracing::warn!(target: "regia_audio", "web audio unlock not installed: {error:?}");
        }
        app.world_mut().insert_non_send(unlocker);
        app.add_systems(Update, sync_web_audio_unlock.before(crate::drain_one_shots));
        // Sync again right after `audio_output_gate` and `audio_resume_retry`, so a same-frame
        // output teardown or rebuild immediately detaches/reattaches `statechange` and runs any
        // deferred permitted auto-resume (ADR-11678).
        app.add_systems(
            PostUpdate,
            sync_web_audio_unlock
                .in_set(PostUpdateSet::AudioSync)
                .after(crate::plugin::audio_output_gate)
                .after(crate::audio_resume_retry),
        );
    }
}

/// Applies the browser unlock to [`Audio`] before the frame's one-shot drain.
fn sync_web_audio_unlock(
    unlocker: Option<NonSendMut<WebAudioUnlocker>>,
    audio: Option<ResMut<Audio>>,
    status: Option<ResMut<AudioUnlockStatus>>,
) {
    let (Some(mut unlocker), Some(mut audio), Some(mut status)) = (unlocker, audio, status) else {
        return;
    };
    unlocker.sync(&mut audio, &mut status);
}
