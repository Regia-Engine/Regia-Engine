// SPDX-License-Identifier: MPL-2.0
//! The accessibility watcher where there is nothing to watch (ADR-16831): Android, whose runner
//! reads the settings from the activity, and iOS and browsers, which report none yet.

use std::sync::Arc;

use winit::window::Window;

use crate::os_accessibility::OsAccessibilitySettings;

/// The watcher behind `crate::OsAccessibilityWatcher`; it never has news.
pub(crate) struct AccessibilityWatch;

impl AccessibilityWatch {
    pub(crate) fn start(_window: &Window, _wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self
    }

    #[allow(clippy::unused_self)]
    pub(crate) fn poll(&mut self) -> Option<OsAccessibilitySettings> {
        None
    }
}
