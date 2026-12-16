// SPDX-License-Identifier: MPL-2.0
//! Android: the store or the APK the player installed owns the app, and an app cannot replace its own package.

/// Always refused: the player updates through the store or a new APK.
pub(crate) fn refusal(product: &str) -> String {
    format!("Android installs {product} as an app package, so update it through the store you got it from.")
}
