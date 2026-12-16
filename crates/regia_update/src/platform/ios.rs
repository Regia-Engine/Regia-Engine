// SPDX-License-Identifier: MPL-2.0
//! iOS and iPadOS: the app bundle is signed and read-only, and only the store or the developer's signing tools
//! replace it.

/// Always refused: the player updates through the App Store, TestFlight or a new signed build.
pub(crate) fn refusal(product: &str) -> String {
    format!(
        "iOS keeps {product} up to date as a signed app, so update it through the App Store or TestFlight."
    )
}
