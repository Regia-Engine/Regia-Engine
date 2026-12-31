// SPDX-License-Identifier: MPL-2.0
//! The OS accessibility settings on macOS (ADR-16831): the workspace's display options, read again
//! when it posts their change notification. macOS has no text size for every app.

use std::sync::Arc;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
use objc2_app_kit::{NSWorkspace, NSWorkspaceAccessibilityDisplayOptionsDidChangeNotification};
use objc2_foundation::NSNotification;
use winit::window::Window;

use crate::os_accessibility::{Mailbox, OsAccessibilitySettings};

/// The watcher behind `crate::OsAccessibilityWatcher`. Not `Send`: it belongs to the main thread,
/// like the window it is attached to.
pub(crate) struct AccessibilityWatch {
    mailbox: Arc<Mailbox>,
    observer: Retained<ProtocolObject<dyn NSObjectProtocol>>,
}

impl AccessibilityWatch {
    pub(crate) fn start(_window: &Window, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let mailbox = Arc::new(Mailbox::default());
        mailbox.put(read());
        let block_mailbox = Arc::clone(&mailbox);
        let block = RcBlock::new(move |_: std::ptr::NonNull<NSNotification>| {
            if block_mailbox.put(read()) {
                wake();
            }
        });
        // SAFETY: a constant AppKit initializes at load and never changes.
        let name = unsafe { NSWorkspaceAccessibilityDisplayOptionsDidChangeNotification };
        let center = NSWorkspace::sharedWorkspace().notificationCenter();
        // SAFETY: no object filter and no queue, so the block runs on the posting thread; it only
        // captures `Send + Sync` values, and the center keeps its own copy until `drop` removes it.
        let observer =
            unsafe { center.addObserverForName_object_queue_usingBlock(Some(name), None, None, &block) };
        Self { mailbox, observer }
    }

    pub(crate) fn poll(&mut self) -> Option<OsAccessibilitySettings> {
        self.mailbox.take()
    }
}

impl Drop for AccessibilityWatch {
    fn drop(&mut self) {
        let center = NSWorkspace::sharedWorkspace().notificationCenter();
        let observer: &AnyObject = (*self.observer).as_ref();
        // SAFETY: `observer` is the token this center returned from `addObserverForName`.
        unsafe { center.removeObserver(observer) };
    }
}

fn read() -> OsAccessibilitySettings {
    let workspace = NSWorkspace::sharedWorkspace();
    OsAccessibilitySettings {
        high_contrast: Some(workspace.accessibilityDisplayShouldIncreaseContrast()),
        text_scale: None,
        reduced_motion: Some(workspace.accessibilityDisplayShouldReduceMotion()),
    }
}
