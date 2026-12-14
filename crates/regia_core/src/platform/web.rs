// SPDX-License-Identifier: MPL-2.0
//! Browser wall-clock milliseconds for diagnostic log records (monotonic [`crate::clock::Instant`]
//! comes from `web_time`).

#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::*;

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = Date, js_name = now)]
    fn date_now() -> f64;
}

/// Browser wall time for diagnostic log records, never for simulation or frame pacing.
#[cfg(target_arch = "wasm32")]
pub(crate) fn unix_millis() -> u64 {
    date_now() as u64
}
