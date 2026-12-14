// SPDX-License-Identifier: MPL-2.0
//! Browser page lifecycle listeners (spec 141 § 8, ADR-11335). The listeners only queue
//! [`WebPageEvent`]s; the runner folds them through `crate::web_lifecycle` on its next callback.
//! `beforeunload`/`unload` are deliberately not observed: they are not save opportunities.

use std::cell::RefCell;
use std::collections::VecDeque;

use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;

use crate::services::ServiceError;
use crate::web_lifecycle::WebPageEvent;

type Listener = Closure<dyn FnMut(web_sys::Event)>;

thread_local! {
    static PAGE_EVENTS: RefCell<VecDeque<WebPageEvent>> = const { RefCell::new(VecDeque::new()) };
    static LISTENERS: RefCell<Vec<(web_sys::EventTarget, &'static str, Listener)>> = const { RefCell::new(Vec::new()) };
}

/// Queues a page signal for the runner: the page listeners use it, and so does the renderer
/// for GPU device or context loss and recovery.
pub fn push_web_page_event(event: WebPageEvent) {
    PAGE_EVENTS.with_borrow_mut(|q| q.push_back(event));
}

/// Takes every queued page signal, oldest first.
pub fn take_web_page_events() -> Vec<WebPageEvent> {
    PAGE_EVENTS.with_borrow_mut(|q| q.drain(..).collect())
}

/// Whether the document is hidden now (a prerendered or background-opened tab starts hidden).
pub fn web_page_hidden() -> bool {
    web_sys::window()
        .and_then(|w| w.document())
        .is_some_and(|d| d.visibility_state() == web_sys::VisibilityState::Hidden)
}

fn persisted(event: &web_sys::Event) -> bool {
    event
        .dyn_ref::<web_sys::PageTransitionEvent>()
        .is_some_and(web_sys::PageTransitionEvent::persisted)
}

/// Installs the page lifecycle listeners once; `Ok(false)` when they are already installed.
///
/// # Errors
/// No browser window or document, or a listener the browser refused.
pub fn install_web_page_listeners() -> Result<bool, ServiceError> {
    if LISTENERS.with_borrow(|l| !l.is_empty()) {
        return Ok(false);
    }
    let window = web_sys::window().ok_or(ServiceError::Unsupported("browser window unavailable"))?;
    let document = window
        .document()
        .ok_or(ServiceError::Unsupported("browser document unavailable"))?;
    let doc_for_visibility = document.clone();
    let doc_for_pageshow = document.clone();
    let listeners: [(web_sys::EventTarget, &'static str, Listener); 6] = [
        (
            document.clone().into(),
            "visibilitychange",
            Closure::new(move |_: web_sys::Event| {
                // Read the state rather than toggling: repeated or reordered events stay correct.
                push_web_page_event(
                    if doc_for_visibility.visibility_state() == web_sys::VisibilityState::Hidden {
                        WebPageEvent::Hidden
                    } else {
                        WebPageEvent::Visible
                    },
                );
            }),
        ),
        (
            document.clone().into(),
            "freeze",
            Closure::new(|_: web_sys::Event| push_web_page_event(WebPageEvent::Freeze)),
        ),
        (
            document.into(),
            "resume",
            Closure::new(|_: web_sys::Event| push_web_page_event(WebPageEvent::Resume)),
        ),
        (
            window.clone().into(),
            "pagehide",
            Closure::new(|e: web_sys::Event| {
                push_web_page_event(WebPageEvent::PageHide {
                    persisted: persisted(&e),
                });
            }),
        ),
        (
            window.clone().into(),
            "pageshow",
            Closure::new(move |e: web_sys::Event| {
                push_web_page_event(WebPageEvent::PageShow {
                    persisted: persisted(&e),
                    hidden: doc_for_pageshow.visibility_state() == web_sys::VisibilityState::Hidden,
                });
            }),
        ),
        (
            window.into(),
            "blur",
            Closure::new(|_: web_sys::Event| push_web_page_event(WebPageEvent::Blur)),
        ),
    ];
    let mut installed = Vec::with_capacity(listeners.len());
    for (target, name, listener) in listeners {
        if let Err(error) = target.add_event_listener_with_callback(name, listener.as_ref().unchecked_ref()) {
            remove_listeners(installed);
            return Err(ServiceError::Os {
                operation: "install_web_page_listeners",
                message: format!("{name}: {error:?}"),
            });
        }
        installed.push((target, name, listener));
    }
    LISTENERS.with_borrow_mut(|l| *l = installed);
    Ok(true)
}

fn remove_listeners(listeners: Vec<(web_sys::EventTarget, &'static str, Listener)>) {
    for (target, name, listener) in listeners {
        // A removal failure leaves a listener that only queues events nobody drains.
        let _ = target.remove_event_listener_with_callback(name, listener.as_ref().unchecked_ref());
    }
}

/// Removes the page lifecycle listeners and drops queued signals (the app stopped).
pub fn remove_web_page_listeners() {
    let listeners = LISTENERS.with_borrow_mut(std::mem::take);
    remove_listeners(listeners);
    PAGE_EVENTS.with_borrow_mut(VecDeque::clear);
}
