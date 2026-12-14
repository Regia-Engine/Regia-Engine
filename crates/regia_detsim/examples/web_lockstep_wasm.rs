// SPDX-License-Identifier: MPL-2.0
//! The browser half of `web_lockstep_hash_corpus` (spec 141 § 9, ADR-11354): the lockstep corpus as a
//! `wasm32-unknown-unknown` cdylib with two plain exports and no imports, so a page instantiates it
//! with `WebAssembly.instantiateStreaming` and no generated glue.
//!
//! - `regia_web_lockstep_run(ticks) -> len`: record the corpus and keep its trace text (0 on failure).
//! - `regia_web_lockstep_ptr() -> ptr`: where that text starts in linear memory.
//!
//! Build: `cargo build --profile web-release --target wasm32-unknown-unknown -p regia_detsim --example
//! web_lockstep_wasm`; the `web_lockstep_matrix` example serves it to a browser and collects the trace.
//! It builds natively too (for clippy), where nothing calls it.

use std::sync::Mutex;

use regia_detsim::web_lockstep::{ArtifactVariant, CORPUS_TICKS, record_corpus};

/// The last trace text; the page copies it out before calling `run` again.
static TRACE: Mutex<Vec<u8>> = Mutex::new(Vec::new());

/// Longest run a page may ask for (ten corpus lengths).
const MAX_TICKS: u32 = CORPUS_TICKS * 10;

/// The `target=` stamp of every trace this build records: `wasm32-threaded` when the build has the
/// `atomics` target feature (only the threaded recipe enables it), else `wasm32-single`. The matrix
/// driver refuses a capture whose stamp is not the variant its row label names (ADR-12310).
const BUILD_STAMP: &str = if cfg!(target_feature = "atomics") {
    ArtifactVariant::Threaded.build_stamp()
} else {
    ArtifactVariant::Single.build_stamp()
};

/// Record `ticks` corpus ticks (1 to `MAX_TICKS`) and keep the trace text; return its length in bytes,
/// or 0 when `ticks` is out of range.
// `#[unsafe(no_mangle)]` is an unsafe attribute; the allow covers exactly this item (ADR-11354).
// SAFETY: the symbol name is unique to this example cdylib, so no other definition can collide with it.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn regia_web_lockstep_run(ticks: u32) -> u32 {
    if ticks == 0 || ticks > MAX_TICKS {
        return 0;
    }
    let text = record_corpus(BUILD_STAMP, ticks).to_text().into_bytes();
    let len = u32::try_from(text.len()).unwrap_or(0);
    *TRACE.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = text;
    len
}

/// Where the last trace text starts. Valid until the next `regia_web_lockstep_run`.
// SAFETY: the symbol name is unique to this example cdylib, so no other definition can collide with it.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn regia_web_lockstep_ptr() -> *const u8 {
    TRACE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ptr()
}
