// SPDX-License-Identifier: MPL-2.0
//! Host seam: the executable bit, folder syncs, and the platforms whose installs never update themselves.
//!
//! The mode rules for Android, iOS and macOS are pure functions compiled on every host, so their tests run on any
//! machine; [`os_refusal`] picks the one for the platform this build targets.

mod android;
mod ios;
mod macos;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::{set_exec, sync_dir};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::{set_exec, sync_dir};

#[cfg(not(any(unix, windows)))]
mod other;
#[cfg(not(any(unix, windows)))]
pub(crate) use other::{set_exec, sync_dir};

pub(crate) use android::refusal as android_refusal;
pub(crate) use ios::refusal as ios_refusal;
pub(crate) use macos::bundle_refusal as macos_bundle_refusal;

/// The player-facing reason this platform never updates an install at `root` itself, or `None` when the other
/// mode rules decide.
pub(crate) fn os_refusal(root: &std::path::Path, product: &str) -> Option<String> {
    if cfg!(target_os = "android") {
        Some(android_refusal(product))
    } else if cfg!(target_os = "ios") {
        Some(ios_refusal(product))
    } else if cfg!(target_os = "macos") {
        macos_bundle_refusal(root, product)
    } else {
        None
    }
}
