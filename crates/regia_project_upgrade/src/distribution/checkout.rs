// SPDX-License-Identifier: MPL-2.0
//! Finding the engine checkout a tool runs from (ADR-10544).

use std::path::{Path, PathBuf};

/// The engine checkout this binary runs from, found at run time (ADR-10544): `REGIA_ENGINE_DIR`
/// when it names a checkout; else the nearest ancestor of the running executable that holds
/// `crates/regia/Cargo.toml` (a `target/<profile>/` build inside a checkout); else, in debug builds
/// only, the checkout this binary was compiled in. A release build carries no build directory
/// (ADR-10354), so a downloaded `regia` outside a checkout finds none.
#[must_use]
pub fn engine_checkout() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok();
    find_engine_checkout(
        regia_core::brand::env_var("REGIA_ENGINE_DIR")
            .ok()
            .map(PathBuf::from),
        exe.as_deref(),
        compiled_checkout(),
    )
}

/// The checkout a debug build was compiled in (this crate's folder → workspace root); release
/// builds return `None` so the path is not in the binary (ADR-10354, ADR-10544).
fn compiled_checkout() -> Option<PathBuf> {
    #[cfg(debug_assertions)]
    {
        Some(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
    }
    #[cfg(not(debug_assertions))]
    {
        None
    }
}

/// [`engine_checkout`]'s order over explicit inputs: the override, the executable's ancestors,
/// then the compiled-in checkout; the first directory with `crates/regia/Cargo.toml` wins,
/// canonicalized without Windows' verbatim `\\?\` prefix (Cargo refuses `path = "//?/C:/…"`,
/// ADR-10616).
#[must_use]
pub fn find_engine_checkout(
    override_dir: Option<PathBuf>,
    exe: Option<&Path>,
    compiled: Option<PathBuf>,
) -> Option<PathBuf> {
    let is_checkout = |dir: &Path| dir.join("crates/regia/Cargo.toml").is_file();
    let from_exe = exe.and_then(|exe| {
        exe.ancestors()
            .skip(1)
            .find(|dir| is_checkout(dir))
            .map(Path::to_path_buf)
    });
    override_dir
        .into_iter()
        .chain(from_exe)
        .chain(compiled)
        .find(|dir| is_checkout(dir))
        .map(|dir| regia_core::project_path::canonicalize_plain(&dir).unwrap_or(dir))
}
