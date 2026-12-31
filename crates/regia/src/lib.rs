// SPDX-License-Identifier: MPL-2.0
//! Public facade over the engine umbrella (`docs/specs/20-hot-reload.md` § 1, ADR-15801).
//!
//! Without `hot-reload`, this crate re-exports `regia_internal`. With `hot-reload`, it re-exports
//! `regia_dylib` and does not link a second copy of the umbrella. `client` and `server` imply
//! `link-static`. `hot-reload` does not name the editor.
//!
//! # Getting started
//!
//! A game is a `Plugin`. [`run`] sets up logging, adds [`DefaultPlugins`] and the
//! game, and hands control to the platform runner until the window closes. This needs a display and
//! a GPU, so the example is compiled but not run:
//!
//! ```no_run
//! use regia::prelude::*;
//!
//! struct MyGame;
//!
//! impl Plugin for MyGame {
//!     fn build(&self, app: &mut App) {
//!         app.add_systems(Startup, hello);
//!     }
//! }
//!
//! fn hello() {
//!     info!("hello from my game");
//! }
//!
//! fn main() {
//!     regia::run(MyGame);
//! }
//! ```
//!
//! For a game in one file see `regia::quick` (feature `quick`).

#[cfg(not(any(feature = "link-static", feature = "hot-reload")))]
compile_error!(
    "regia needs `link-static` (the default, and implied by `client` and `server`) or `hot-reload`"
);

#[cfg(feature = "hot-reload")]
pub use regia_dylib::*;
#[cfg(all(feature = "link-static", not(feature = "hot-reload")))]
pub use regia_internal::*;

/// Which copy of the engine this facade links.
///
/// `"static"` is the `regia_internal` umbrella. `"dynamic"` is `regia_dylib`. When both
/// `link-static` and `hot-reload` are enabled, the dylib is the copy that is linked.
#[must_use]
pub fn hot_reload_facade_link() -> &'static str {
    if cfg!(feature = "hot-reload") {
        "dynamic"
    } else {
        "static"
    }
}

#[cfg(test)]
mod kib_hot_reload_facade {
    /// Default features link one static umbrella. The facade's runtime token is that crate's token.
    #[cfg(not(feature = "hot-reload"))]
    #[test]
    fn kib_hot_reload_facade_static_link_is_one_internal_copy() {
        assert_eq!(crate::hot_reload_facade_link(), "static");
        assert_eq!(
            crate::hot_reload_runtime_global(),
            regia_internal::hot_reload_runtime_global()
        );
        assert_eq!(crate::hot_reload_runtime_owner(), "regia_internal");
        let name = std::any::type_name::<crate::DefaultPlugins>();
        assert!(
            name.starts_with("regia_internal::"),
            "DefaultPlugins is defined at {name}"
        );
        assert_eq!(name, std::any::type_name::<regia_internal::DefaultPlugins>());
    }

    /// `hot-reload` links the dylib only. The facade's runtime token is the dylib's token.
    #[cfg(feature = "hot-reload")]
    #[test]
    fn kib_hot_reload_facade_dynamic_link_is_the_dylib_copy() {
        assert_eq!(crate::hot_reload_facade_link(), "dynamic");
        assert_eq!(
            crate::hot_reload_runtime_global(),
            regia_dylib::hot_reload_runtime_global()
        );
        assert_eq!(crate::hot_reload_runtime_owner(), "regia_internal");
        let through_facade = std::any::type_name::<crate::DefaultPlugins>();
        let through_dylib = std::any::type_name::<regia_dylib::DefaultPlugins>();
        assert_eq!(
            through_facade, through_dylib,
            "the facade and the dylib name different DefaultPlugins types"
        );
        assert!(
            through_facade.starts_with("regia_internal::"),
            "DefaultPlugins is defined at {through_facade}"
        );
    }
}

// The Rust examples of the game-modes user-guide page run as doctests (GR-8.2):
// `cargo test -p regia --features net --doc doctests_in_game_modes_page_compile`.
#[cfg(all(doctest, feature = "net"))]
#[doc = include_str!("../../../book/user-guide/game-modes.md")]
mod doctests_in_game_modes_page_compile {}
