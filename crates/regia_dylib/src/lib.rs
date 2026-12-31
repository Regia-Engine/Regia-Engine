// SPDX-License-Identifier: MPL-2.0
//! One shared copy of the engine for hot reload (`docs/specs/20-hot-reload.md` § 1, ADR-015, ADR-15801).
//!
//! The editor and every reloaded game dylib link this crate, so statics, `TypeId`s and the
//! allocator are not duplicated. This crate re-exports `regia_internal`. The public `regia`
//! facade re-exports this crate when its `hot-reload` feature is on, and re-exports `regia_internal`
//! otherwise, so a hot-reload build does not also link the static umbrella. A game opts in with
//! its own `hot-reload` feature (see the project templates), which the editor passes to `cargo rustc`.
//!
//! Every artifact that links this dylib (the host and each game or sim dylib) must be built with
//! `-C prefer-dynamic` so all of them load the toolchain's `libstd` and share one allocator. On
//! Linux the editor refuses a game load when it has a static `std` (`GameLibraryError::StaticStd`);
//! elsewhere this is not detected, and a static `std` next to a `prefer-dynamic` game dylib can
//! corrupt the heap. A `prefer-dynamic` process also needs the toolchain's
//! `lib/rustlib/<target>/lib` directory on `LD_LIBRARY_PATH` (Linux) or `PATH` (Windows), or the
//! system loader fails before any engine code runs. Enable the same `regia` features as the
//! launcher through this crate's features of the same names; the `[features]` table in
//! `Cargo.toml` is the full list (including `client` and `server`, and a `default` that mirrors
//! `regia_internal`'s), so the shared copy matches the launcher.
//!
//! With `client`, the GPU, window, font, audio and gamepad crates sit in a second library,
//! `regia_dylib_platform`, which this one links: together they would pass the Windows limit of
//! 65,535 exports per DLL (ADR-16806). Both files land in the same directory, so a process that
//! finds this library finds that one.

pub use regia_internal::*;

// Naming the crate makes rustc take its third-party crates from that library instead of linking a
// second copy of them here.
#[cfg(feature = "client")]
use regia_dylib_platform as _;

#[cfg(test)]
mod kib_hot_reload_facade {
    /// The engine umbrella is `regia_internal`. The public crate and this dylib re-export that
    /// one definition, so a hot-reload host and a game library do not each own a copy.
    #[test]
    fn kib_hot_reload_facade_umbrella_is_regia_internal() {
        let through_regia = std::any::type_name::<regia::DefaultPlugins>();
        let through_dylib = std::any::type_name::<crate::DefaultPlugins>();
        assert_eq!(
            through_regia, through_dylib,
            "the public facade and the dylib name different DefaultPlugins types"
        );
        assert!(
            through_dylib.starts_with("regia_internal::"),
            "hot-reload facade split is unbuilt; DefaultPlugins is defined at {through_dylib}"
        );
        assert_eq!(
            regia::hot_reload_runtime_global(),
            crate::hot_reload_runtime_global(),
            "the facade and the dylib do not share one runtime token"
        );
        assert_eq!(crate::hot_reload_runtime_owner(), "regia_internal");
        assert_eq!(regia::hot_reload_runtime_owner(), "regia_internal");
    }
}
