// SPDX-License-Identifier: MPL-2.0
//! Shipping-profile probe for the shipping audit (`tests/web_agent_browser.rs`): a wasm module
//! built the way a shipping game is (no `facade-js`, no bridge installed), so the audit can be run
//! on a real wasm-bindgen output that must pass, beside `bridge_probe`'s output that must fail.

#[cfg(target_arch = "wasm32")]
mod ship {
    use wasm_bindgen::prelude::*;

    /// Writes the page title, as a stand-in for a game's start-up.
    #[wasm_bindgen(start)]
    pub fn start() {
        if let Some(document) = web_sys::window().and_then(|w| w.document()) {
            document.set_title("ship probe");
        }
    }
}
