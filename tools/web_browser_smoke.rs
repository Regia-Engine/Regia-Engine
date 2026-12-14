// SPDX-License-Identifier: MPL-2.0
//! Standalone native browser test entry; includes the exact Cargo test modules and temp helper.
//! Default: hello suite; `--cfg regia_browser_foundation` selects the foundation suite.
//! Declare `--check-cfg 'cfg(regia_browser_foundation)' --check-cfg 'cfg(test)'` when compiling.
#![cfg(not(target_arch = "wasm32"))]

extern crate self as regia_test_utils;

/// The engine's existing process/counter-based temporary-directory implementation.
#[path = "../crates/regia_test_utils/src/temp.rs"]
pub mod temp;
pub use temp::TempDir;

#[cfg(regia_browser_foundation)]
#[path = "../crates/regia_app/tests/browser_frames.rs"]
mod foundation;
#[cfg(not(regia_browser_foundation))]
#[path = "../crates/regia_app/tests/browser_hello.rs"]
mod hello;
