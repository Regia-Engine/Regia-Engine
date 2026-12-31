// SPDX-License-Identifier: MPL-2.0
//! The third-party platform stack as one shared library (`docs/specs/20-hot-reload.md` § 1,
//! ADR-015, ADR-16806).
//!
//! A Windows DLL holds at most 65,535 exports, and a Rust dylib exports the public symbols of every
//! crate linked into it. This library holds the crates the engine reaches the machine through (GPU,
//! window, fonts, audio, gamepads) and everything below them; `regia_dylib` links it and holds the
//! engine crates and the remaining third-party ones. `cargo xtask check-exports` counts both.
//!
//! Only `regia_dylib` names this crate. Games, extensions and the editor link `regia_dylib` and get
//! this library through it; the loader finds both in the same directory. No engine crate may be a
//! dependency here.
//!
//! The re-exports make rustc link each crate into this library: a dependency that no code names is
//! not linked. They are not an API; use `regia`'s own re-exports.

pub use cosmic_text;
pub use cpal;
#[cfg(not(any(target_os = "freebsd", target_os = "android")))]
pub use gilrs;
pub use kira;
pub use symphonia;
pub use wgpu;
pub use winit;
