// SPDX-License-Identifier: MPL-2.0
//! Browser input backend (spec 141 § 6, ADR-11330). wasm32 only; the rules live in
//! `web_input.rs` and are tested on every platform.
//!
//! winit's web backend keeps delivering keyboard, mouse, wheel and touch events into the action
//! system. This backend adds what winit does not do: page visibility and pointer-lock changes
//! (which release held input through [`WebInputGuard`]), a window capture-phase key filter that
//! keeps browser-reserved shortcuts and IME composition keystrokes away from the game, and the
//! Gamepad API poll with standard-layout mapping and player remaps ([`WebGamepads`]).

use std::cell::RefCell;
use std::collections::VecDeque;

use regia_app::prelude::*;
use regia_platform::{
    GamepadAxisChanged, GamepadButtonChanged, GamepadConnected, GamepadDisconnected, WindowFocused,
};
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;

use crate::gamepad_ios::SnapshotMessages;
use crate::web_input::{
    KeyModifiers, KeyRoute, PointerLockRefusal, RawWebGamepad, WebActivation, WebGamepads, WebInputGuard,
    WebInputStatus, WebSignal, route_key,
};

thread_local! {
    /// Page observations queued by the DOM listeners, drained once per frame.
    static SIGNALS: RefCell<VecDeque<WebSignal>> = const { RefCell::new(VecDeque::new()) };
}

/// Most queued observations kept between frames (a frozen page must not grow without bound).
const MAX_SIGNALS: usize = 64;

fn push_signal(signal: WebSignal) {
    SIGNALS.with_borrow_mut(|queue| {
        if queue.len() == MAX_SIGNALS {
            queue.pop_front();
        }
        queue.push_back(signal);
    });
}

type Listener = Closure<dyn FnMut(web_sys::Event)>;

/// The DOM listeners and gamepad state of the browser input backend. Non-send (browser thread).
pub struct WebInputBackend {
    listeners: Vec<(web_sys::EventTarget, &'static str, bool, Listener)>,
    /// Browser gamepads; the remap UI drives it through [`WebInputBackend::gamepads_mut`].
    gamepads: WebGamepads,
    /// Set when `navigator.getGamepads` is missing or throws (logged once).
    gamepad_api_failed: bool,
}

impl WebInputBackend {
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

    /// Installs the page listeners on the current window and document.
    pub fn install() -> Result<Self, wasm_bindgen::JsValue> {
        let mut backend = Self {
            listeners: Vec::new(),
            gamepads: WebGamepads::default(),
            gamepad_api_failed: false,
        };
        let window = web_sys::window().ok_or_else(|| wasm_bindgen::JsValue::from_str("no window"))?;
        let document = window
            .document()
            .ok_or_else(|| wasm_bindgen::JsValue::from_str("no document"))?;
        let doc = document.clone();
        backend.listen(&document, "visibilitychange", false, move |_| {
            push_signal(if doc.hidden() {
                WebSignal::PageHidden
            } else {
                WebSignal::PageVisible
            });
        })?;
        for (kind, signal) in [
            ("pagehide", WebSignal::PageHidden),
            ("freeze", WebSignal::PageHidden),
            ("pageshow", WebSignal::PageVisible),
            ("resume", WebSignal::PageVisible),
        ] {
            let target: &web_sys::EventTarget = if kind == "freeze" || kind == "resume" {
                &document
            } else {
                &window
            };
            backend.listen(target, kind, false, move |_| push_signal(signal))?;
        }
        let doc = document.clone();
        backend.listen(&document, "pointerlockchange", false, move |_| {
            push_signal(if doc.pointer_lock_element().is_some() {
                WebSignal::PointerLockAcquired
            } else {
                WebSignal::PointerLockLost
            });
        })?;
        backend.listen(&document, "pointerlockerror", false, |_| {
            push_signal(WebSignal::PointerLockError);
        })?;
        // Capture phase on the window runs before winit's canvas listeners: a reserved shortcut
        // or an IME keystroke stops here on keydown, so the game never sees it and (no
        // preventDefault) the browser keeps its default. Keyups still reach winit so a key held
        // before a modifier was pressed cannot stick. Escape while pointer lock is active also
        // stops on keydown so releasing lock never toggles a game binding on the same frame.
        let doc = document.clone();
        backend.listen(&window, "keydown", true, move |event: web_sys::Event| {
            let Ok(key) = event.dyn_into::<web_sys::KeyboardEvent>() else {
                return;
            };
            if key.code() == "Escape" && doc.pointer_lock_element().is_some() {
                key.stop_propagation();
                return;
            }
            let mods = KeyModifiers {
                ctrl: key.ctrl_key(),
                alt: key.alt_key(),
                shift: key.shift_key(),
                meta: key.meta_key(),
            };
            if route_key(&key.code(), &key.key(), key.is_composing(), mods) != KeyRoute::Game {
                key.stop_propagation();
            }
        })?;
        if document.hidden() {
            push_signal(WebSignal::PageHidden);
        }
        Ok(backend)
    }

    /// The browser gamepads (remaps, the remap capture, unknown layouts).
    pub fn gamepads_mut(&mut self) -> &mut WebGamepads {
        &mut self.gamepads
    }

    /// Polls `navigator.getGamepads()` once and returns this frame's gamepad messages; `active`
    /// is [`WebInputGuard::gamepads_active`] (false reads neutral values with the same ids).
    pub fn poll_messages(&mut self, active: bool) -> SnapshotMessages {
        let pads = self.poll_gamepads();
        self.gamepads.update(&pads, active)
    }

    fn poll_gamepads(&mut self) -> Vec<RawWebGamepad> {
        let Some(window) = web_sys::window() else {
            return Vec::new();
        };
        let list = match window.navigator().get_gamepads() {
            Ok(list) => list,
            Err(error) => {
                if !self.gamepad_api_failed {
                    self.gamepad_api_failed = true;
                    tracing::info!(target: "regia_input", "web gamepads unavailable: {error:?}");
                }
                return Vec::new();
            }
        };
        let mut pads = Vec::new();
        for entry in list.iter() {
            // Empty slots are null. Read structurally (web-sys getters are structural), so a
            // test's injected `getGamepads()` objects read exactly like real `Gamepad`s.
            if !entry.is_object() {
                continue;
            }
            let pad: web_sys::Gamepad = entry.unchecked_into();
            let buttons = pad
                .buttons()
                .iter()
                .map(|b| {
                    if b.is_object() {
                        b.unchecked_into::<web_sys::GamepadButton>().value() as f32
                    } else {
                        0.0
                    }
                })
                .collect();
            let axes = pad
                .axes()
                .iter()
                .map(|a| a.as_f64().unwrap_or(0.0) as f32)
                .collect();
            pads.push(RawWebGamepad {
                index: pad.index(),
                id: pad.id(),
                mapping: match pad.mapping() {
                    web_sys::GamepadMappingType::Standard => "standard".to_owned(),
                    _ => String::new(),
                },
                connected: pad.connected(),
                buttons,
                axes,
            });
        }
        pads
    }
}

impl Drop for WebInputBackend {
    fn drop(&mut self) {
        for (target, kind, capture, closure) in self.listeners.drain(..) {
            // Removal cannot meaningfully fail; the closure is freed either way.
            let _ = target.remove_event_listener_with_callback_and_bool(
                kind,
                closure.as_ref().unchecked_ref(),
                capture,
            );
        }
    }
}

/// Requests pointer lock on the target element of a gesture `event`, inside that event's
/// callback. A synthetic event, a hidden page, a lock already active and the pause UI are
/// refused by [`WebInputGuard::request_pointer_lock`]; after an Escape use
/// [`resume_pointer_lock_in_event`] from the pause UI's resume control instead.
pub fn request_pointer_lock_in_event(
    guard: &mut WebInputGuard,
    event: &web_sys::Event,
    target: &web_sys::Element,
) -> Result<(), PointerLockRefusal> {
    let activation = if event.is_trusted() {
        WebActivation::Trusted
    } else {
        WebActivation::Synthetic
    };
    guard.request_pointer_lock(activation)?;
    target.request_pointer_lock();
    Ok(())
}

/// The pause UI's resume control: ends the pause and requests pointer lock on `target` in the
/// trusted `event`'s callback.
pub fn resume_pointer_lock_in_event(
    guard: &mut WebInputGuard,
    event: &web_sys::Event,
    target: &web_sys::Element,
) -> Result<(), PointerLockRefusal> {
    let activation = if event.is_trusted() {
        WebActivation::Trusted
    } else {
        WebActivation::Synthetic
    };
    guard.resume_from_pause(activation)?;
    target.request_pointer_lock();
    Ok(())
}

/// Folds the page observations the listeners queued since the last call into `guard` and
/// returns how many there were. [`crate::InputPlugin`] calls it once per frame.
pub fn drain_page_signals(guard: &mut WebInputGuard) -> usize {
    let signals: Vec<WebSignal> = SIGNALS.with_borrow_mut(|queue| queue.drain(..).collect());
    for signal in &signals {
        guard.signal(*signal);
    }
    signals.len()
}

/// The gamepad message writers of [`poll_web_input`].
type PadWriters<'w> = (
    MessageWriter<'w, GamepadConnected>,
    MessageWriter<'w, GamepadDisconnected>,
    MessageWriter<'w, GamepadButtonChanged>,
    MessageWriter<'w, GamepadAxisChanged>,
);

/// Drains the page observations into the guard, follows canvas focus from winit's focus
/// messages, polls the Gamepad API and writes the gamepad messages and the status.
pub(crate) fn poll_web_input(
    backend: Option<NonSendMut<WebInputBackend>>,
    mut guard: ResMut<WebInputGuard>,
    mut status: ResMut<WebInputStatus>,
    mut focus: MessageReader<WindowFocused>,
    (mut connected, mut disconnected, mut buttons, mut axes): PadWriters<'_>,
) {
    let _span = tracing::trace_span!("web_input_poll").entered();
    for message in focus.read() {
        guard.signal(if message.focused {
            WebSignal::CanvasFocus
        } else {
            WebSignal::CanvasBlur
        });
    }
    drain_page_signals(&mut guard);
    let Some(mut backend) = backend else {
        *status = guard.status(Vec::new());
        return;
    };
    let messages = backend.poll_messages(guard.gamepads_active());
    connected.write_batch(messages.connected);
    disconnected.write_batch(messages.disconnected);
    buttons.write_batch(messages.buttons);
    axes.write_batch(messages.axes);
    *status = guard.status(backend.gamepads.unknown_layouts());
}

/// Installs the browser backend into `app` (called by [`crate::InputPlugin`] on wasm32).
pub(crate) fn install(app: &mut App) {
    app.init_resource::<WebInputGuard>();
    app.insert_resource(WebInputGuard::default().status(Vec::new()));
    match WebInputBackend::install() {
        Ok(backend) => {
            app.world_mut().insert_non_send(backend);
        }
        Err(error) => tracing::warn!(target: "regia_input", "web input listeners not installed: {error:?}"),
    }
}
