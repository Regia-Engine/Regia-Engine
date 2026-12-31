// SPDX-License-Identifier: MPL-2.0
//! The facade's JavaScript export (`facade-js`, wasm32 only): `window.regiaAgent.call(text)`
//! returns a promise of the facade's answer. Calls queue up and are handled at the next
//! [`pump`], inside the game's frame loop where the host is borrowable; a hidden page whose frame
//! loop the browser throttles answers late, as its game would.
//!
//! A shipping package never enables this feature, and `audit_package` refuses a module that has
//! the `regia_web_bridge_` export or the `regiaAgent` marker.

use std::cell::RefCell;

use js_sys::{Function, Object, Promise, Reflect};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;

use crate::facade::{Answer, Facade, WebGameHost};
use crate::wire::FromPage;

struct State {
    facade: Facade,
    queue: Vec<(String, Function)>,
    waiting: Vec<(u64, Function)>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// Whether the facade is installed in this page (also the export the shipping audit looks for).
#[wasm_bindgen(js_name = regia_web_bridge_installed)]
#[must_use]
pub fn installed() -> bool {
    STATE.with(|s| s.borrow().is_some())
}

/// Installs `window.regiaAgent`. Call once from a development package's start-up; a second call
/// is a no-op.
pub fn install() -> Result<(), JsValue> {
    if installed() {
        return Ok(());
    }
    let window = web_sys::window().ok_or_else(|| JsValue::from_str("no window"))?;
    STATE.with(|s| {
        *s.borrow_mut() = Some(State {
            facade: Facade::new(),
            queue: Vec::new(),
            waiting: Vec::new(),
        });
    });
    let call = Closure::<dyn FnMut(String) -> Promise>::new(|text: String| {
        let mut text = Some(text);
        Promise::new(&mut |resolve, _reject| {
            if let Some(text) = text.take() {
                STATE.with(|s| {
                    if let Some(state) = s.borrow_mut().as_mut() {
                        state.queue.push((text, resolve));
                    }
                });
            }
        })
    });
    let agent = Object::new();
    Reflect::set(&agent, &JsValue::from_str("call"), call.as_ref().unchecked_ref())?;
    Reflect::set(&window, &JsValue::from_str("regiaAgent"), &agent)?;
    // The page owns the closure for its lifetime.
    call.forget();
    Ok(())
}

/// Advances pending work by one frame, then handles queued calls. The host calls it once per page
/// frame with `performance.now()`. In that order the frame that takes a call is not one of the frames
/// the call waits for: it ran before the call was known.
pub fn pump(host: &mut dyn WebGameHost, now_ms: f64) {
    let _span = tracing::trace_span!("web_bridge_pump").entered();
    let resolved = STATE.with(|s| {
        let mut out: Vec<(Function, String)> = Vec::new();
        let mut borrow = s.borrow_mut();
        let Some(state) = borrow.as_mut() else {
            return out;
        };
        state.facade.tick(host, now_ms);
        for (text, resolve) in std::mem::take(&mut state.queue) {
            match state.facade.handle(host, &text) {
                Answer::Now(frame) => out.push((resolve, encode(&frame))),
                Answer::Later(seq) => state.waiting.push((seq, resolve)),
            }
        }
        for reply in state.facade.take_completed() {
            if let Some(at) = state.waiting.iter().position(|(seq, _)| *seq == reply.seq) {
                let (_, resolve) = state.waiting.remove(at);
                out.push((resolve, encode(&FromPage::Reply(reply))));
            }
        }
        out
    });
    // Resolved outside the borrow: a resolve callback may call back into the facade.
    for (resolve, text) in resolved {
        let _ = resolve.call1(&JsValue::NULL, &JsValue::from_str(&text));
    }
}

fn encode(frame: &FromPage) -> String {
    serde_json::to_string(frame).unwrap_or_else(|e| {
        format!("{{\"kind\":\"refused\",\"error\":{{\"code\":-32603,\"message\":\"encode: {e}\"}}}}")
    })
}
