// SPDX-License-Identifier: MPL-2.0
//! The directory a packaged game reads its shipped files from (ADR-8827).
//!
//! Linux, Windows and the Steam Deck packages put `content/`, `assets/`, `build_info.json` and the
//! notices beside the executable. A macOS `.app` cannot: `Contents/MacOS` holds code only (codesign
//! treats every file there as code), so `regia package --platform macos` puts them in
//! `Contents/Resources`. Every runtime lookup of a shipped file starts from [`package_dir`], which
//! is the executable's directory everywhere except inside a bundle.
//!
//! The rule is plain path logic, the same on every host, so the Linux tests cover it.

use std::path::{Path, PathBuf};

/// `<Name>.app/Contents/Resources` when `exe_dir` is a bundle's `Contents/MacOS`, else `None`.
#[must_use]
pub fn bundle_resources_dir(exe_dir: &Path) -> Option<PathBuf> {
    let contents = exe_dir.parent()?;
    (exe_dir.file_name()? == "MacOS" && contents.file_name()? == "Contents")
        .then(|| contents.join("Resources"))
}

/// The package directory for an executable directory: the bundle's `Contents/Resources` when
/// `exe_dir` is a bundle's `Contents/MacOS` and that directory exists (`is_dir`), else `exe_dir`.
#[must_use]
pub fn package_dir_of(exe_dir: &Path, is_dir: impl Fn(&Path) -> bool) -> PathBuf {
    bundle_resources_dir(exe_dir)
        .filter(|dir| is_dir(dir))
        .unwrap_or_else(|| exe_dir.to_path_buf())
}

/// [`package_dir_of`] for the running executable; `None` when the OS does not report it.
#[must_use]
pub fn package_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(package_dir_of(exe.parent()?, Path::is_dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bundle_reads_from_resources_and_everything_else_from_the_exe_dir() {
        let bundle = Path::new("/Applications/My Game.app/Contents/MacOS");
        assert_eq!(
            bundle_resources_dir(bundle),
            Some(PathBuf::from("/Applications/My Game.app/Contents/Resources"))
        );
        assert_eq!(
            package_dir_of(bundle, |_| true),
            PathBuf::from("/Applications/My Game.app/Contents/Resources")
        );
        // A bundle without Resources (a hand-made one) keeps the old rule.
        assert_eq!(package_dir_of(bundle, |_| false), bundle);
        for flat in ["/opt/game", "/opt/MacOS", "/Contents/MacOS/x", "MacOS", "/"] {
            let dir = Path::new(flat);
            assert_eq!(package_dir_of(dir, |_| true), dir, "{flat}");
        }
    }
}
