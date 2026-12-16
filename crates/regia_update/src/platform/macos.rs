// SPDX-License-Identifier: MPL-2.0
//! macOS: a `.app` bundle carries a code signature over every file inside it. Replacing files in place breaks the
//! signature, and Gatekeeper then refuses to start the app, so an install inside a bundle never updates itself.

use std::path::{Component, Path};

/// Whether `root` is inside a `.app` bundle: any folder on the path whose name ends in `.app`, ignoring case.
pub(crate) fn in_app_bundle(root: &Path) -> bool {
    root.components().any(|part| match part {
        Component::Normal(name) => {
            let name = name.to_string_lossy();
            name.len() > 4 && name.to_ascii_lowercase().ends_with(".app")
        }
        _ => false,
    })
}

/// Refused inside a `.app` bundle; a plain folder install (a tarball unpacked by hand) follows the other rules.
pub(crate) fn bundle_refusal(root: &Path, product: &str) -> Option<String> {
    in_app_bundle(root).then(|| {
        format!(
            "This copy of {product} is a signed macOS app, so download the new release and replace the app with it."
        )
    })
}
