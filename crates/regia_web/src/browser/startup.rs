// SPDX-License-Identifier: MPL-2.0
//! Dependency-free startup UI. All text enters the DOM as text, never HTML.

use wasm_bindgen::JsCast;
use web_sys::{CustomEvent, CustomEventInit, HtmlCanvasElement};

use super::dom::Listener;
use crate::{PlayerOptions, WebError};

const ENGLISH: &str = regia_viewer_pack::STARTUP_MESSAGES;

fn message(options: &PlayerOptions, key: &str) -> String {
    options.messages.get(key).cloned().unwrap_or_else(|| {
        ENGLISH
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(" = ")?;
                (name == key).then(|| value.to_owned())
            })
            .unwrap_or_else(|| key.to_owned())
    })
}

/// An overlay and its retry listener. Dropping it removes both.
pub(super) struct Overlay {
    element: web_sys::Element,
    pub(super) category: String,
    _retry: Listener,
}

impl Drop for Overlay {
    fn drop(&mut self) {
        self.element.remove();
    }
}

/// Shows only failures that can prevent a usable viewer.
pub(super) fn show(canvas: &HtmlCanvasElement, options: &PlayerOptions, code: &str) -> Option<Overlay> {
    if !options.overlay {
        return None;
    }
    let category = regia_viewer_pack::startup_category(code)?;
    let parent = canvas.parent_element()?;
    let document = canvas.owner_document()?;
    let section = document.create_element("section").ok()?;
    let label = document.create_element("p").ok()?;
    let button = document.create_element("button").ok()?;
    let data_code = if category == "no-gpu" {
        "no_webgpu_or_webgl2".to_owned()
    } else {
        category.replace('-', "_")
    };
    section
        .set_attribute("data-regia-startup-error", &data_code)
        .ok()?;
    section.set_attribute("role", "alert").ok()?;
    section.set_attribute("aria-live", "assertive").ok()?;
    section.set_attribute("style", "position:absolute;inset:0;z-index:10;box-sizing:border-box;padding:24px;background:#17202a;color:#fff;font:16px/1.5 system-ui;overflow:auto;touch-action:auto").ok()?;
    label.set_text_content(Some(&message(options, &format!("viewer-startup-{category}"))));
    button.set_text_content(Some(&message(options, "viewer-startup-retry")));
    button.set_attribute("type", "button").ok()?;
    button.set_attribute("style", "min-width:44px;min-height:44px;padding:10px 20px;font:inherit;touch-action:manipulation;cursor:pointer").ok()?;
    section.append_child(&label).ok()?;
    section.append_child(&button).ok()?;
    if let Some(element) = parent.dyn_ref::<web_sys::HtmlElement>() {
        let position = web_sys::window()?
            .get_computed_style(element)
            .ok()??
            .get_property_value("position")
            .ok()?;
        if position == "static" {
            let _ = element.style().set_property("position", "relative");
        }
    }
    let retry = Listener::new(button.as_ref(), "click", true, |_| {
        if let Some(window) = web_sys::window() {
            let _ = window.location().reload();
        }
    });
    parent.append_child(&section).ok()?;
    Some(Overlay {
        category: data_code,
        element: section,
        _retry: retry,
    })
}

/// Creation can fail before a viewer exists. Keep the overlay alive on the canvas's parent until reload.
pub(super) fn creation_error(canvas: &HtmlCanvasElement, options: &PlayerOptions, error: &WebError) {
    if let Some(overlay) = show(canvas, options, error.code) {
        // The browser retains this tiny retry closure for the failure page's lifetime. There is no viewer
        // instance to own it; a subsequent successful create removes the old overlay through `clear`.
        FAILED.with(|failed| failed.borrow_mut().push((canvas.clone(), overlay)));
    }
    let init = CustomEventInit::new();
    if let Ok(detail) =
        super::js::to_js(&serde_json::json!({"type":"error", "code":error.code, "message":error.message}))
    {
        init.set_detail(&detail);
        if let Ok(event) = CustomEvent::new_with_event_init_dict("regia-error", &init) {
            let _ = canvas.dispatch_event(&event);
        }
    }
}

thread_local! {
    static FAILED: std::cell::RefCell<Vec<(HtmlCanvasElement, Overlay)>> = const { std::cell::RefCell::new(Vec::new()) };
}

pub(super) fn clear(canvas: &HtmlCanvasElement) {
    FAILED.with(|failed| failed.borrow_mut().retain(|(other, _)| other != canvas));
}
