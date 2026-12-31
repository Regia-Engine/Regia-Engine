// SPDX-License-Identifier: MPL-2.0

//! The vendored winit tree still contains each carried patch family.
//!
//! These checks read source. They do not open a window. A compositor round-trip of the Wayland
//! clipboard needs a running compositor and is not asserted here.

use std::fs;
use std::path::{Path, PathBuf};

fn vendor() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vendor/winit")
}

fn text(relative: &str) -> String {
    let path = vendor().join(relative);
    fs::read_to_string(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()))
}

fn assert_no_protocol_xml(dir: &Path) {
    let entries = fs::read_dir(dir).unwrap_or_else(|err| panic!("{}: {err}", dir.display()));
    for entry in entries {
        let entry = entry.unwrap_or_else(|err| panic!("{err}"));
        let path = entry.path();
        if path.is_dir() {
            assert_no_protocol_xml(&path);
        } else {
            assert_ne!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("xml"),
                "{} is a protocol file",
                path.display()
            );
        }
    }
}

#[test]
fn windows_dpi_uses_the_suggested_rect() {
    let events = text("src/platform_impl/windows/event_loop.rs");
    assert!(
        events.contains("WIN10_BUILD_VERSION.is_some_and(|build| build < 22000)"),
        "Windows 11 does not take the suggested WM_DPICHANGED rectangle"
    );
    assert!(events.contains("new_outer_rect = suggested_rect;"));
}

#[test]
fn wayland_text_input_dies_with_the_seat() {
    let seat = text("src/platform_impl/linux/wayland/seat/mod.rs");
    assert!(
        seat.contains("destroyed in `remove_seat`"),
        "the text input is still tied to a seat capability"
    );
}

#[test]
fn x11_scale_uses_the_server_dpi_first() {
    let randr = text("src/platform_impl/linux/x11/util/randr.rs");
    assert!(randr.contains("fn default_dpi_factor("));
    assert!(
        randr.contains("use the X server's configured screen DPI before"),
        "X11 scale still prefers the panel's physical DPI"
    );
}

#[test]
fn macos_terminate_can_become_a_close_request() {
    let app = text("src/platform_impl/macos/app_state.rs");
    assert!(app.contains("fn app_should_terminate("));
    assert!(app.contains("NSApplicationTerminateReply::NSTerminateCancel"));
}

#[test]
fn wayland_clipboard_bounds_png_and_reads_primary() {
    let clipboard = text("src/platform_impl/linux/wayland/clipboard.rs");
    assert!(clipboard.contains("pub const MAX_TRANSFER_BYTES: usize = 16 * 1024 * 1024;"));
    assert!(clipboard.contains("pub const IMAGE_PNG_MIME: &str = \"image/png\";"));
    assert!(
        clipboard.contains("PRIMARY"),
        "the PRIMARY selection is not offered"
    );
}

#[test]
fn ime_repairs_are_present_on_each_desktop_backend() {
    assert!(text("src/window.rs").contains("pub fn reset_ime(&self)"));
    assert!(text("src/platform_impl/macos/ime_document.rs").contains("struct ImeDocument"));
    assert!(text("src/platform/latin_layout.rs").contains("fn is_latin_layout("));
    assert!(text("src/platform/wayland.rs").contains("fn set_ime_surrounding_text("));
    let view = text("src/platform_impl/macos/view.rs");
    assert!(view.contains("fn queue_commit("));
    assert!(
        view.contains("if has_marked && self.is_ime_enabled() && !is_control"),
        "insertText applies a replacement before it decides to deliver the text"
    );
    let insert = view.split("fn insert_text(").nth(1).expect("insert_text");
    let decided = insert
        .find("if has_marked && self.is_ime_enabled() && !is_control")
        .expect("commit branch");
    assert!(
        !insert[..decided].contains("self.replaced("),
        "insertText replaces text before deciding whether to deliver it"
    );
}

#[test]
fn a_lost_wayland_frame_callback_does_not_freeze_redraws() {
    let state = text("src/platform_impl/linux/wayland/window/state.rs");
    assert!(state.contains("pub fn frame_callback_overdue("));
    assert!(state.contains("XdgWindowState::SUSPENDED"));
    let events = text("src/platform_impl/linux/wayland/event_loop/mod.rs");
    assert!(events.contains("frame_callback_overdue(Instant::now())"));
    assert!(events.contains("WindowEvent::Occluded(true)"));
}

#[test]
fn macos_live_resize_delivers_queued_events() {
    let app = text("src/platform_impl/macos/app_state.rs");
    assert!(app.contains("fn dispatch_queued("));
    assert!(app.contains("queue_closure_in_common_modes"));
    assert!(
        !app.contains("pending_dispatch"),
        "the uncarried dispatch counter came along"
    );
}

#[test]
fn windows_menu_loop_releases_held_keys() {
    let keyboard = text("src/platform_impl/windows/keyboard.rs");
    assert!(keyboard.contains("WM_KILLFOCUS | WM_ENTERMENULOOP =>"));
    assert!(keyboard.contains("mod menu_loop_tests"));
    assert!(
        !keyboard.contains("mod alt_code_tests"),
        "the uncarried Alt-code tests came along"
    );
}

#[test]
fn macos_fullscreen_transitions_undo_and_keep_maximize() {
    let delegate = text("src/platform_impl/macos/window_delegate.rs");
    assert!(delegate.contains("fn finish_fullscreen_toggle("));
    assert!(delegate.contains("fn undo_fullscreen_enter("));
    assert!(delegate.contains("fn fullscreen_cleanup_on_close("));
    assert!(
        delegate.contains("FullscreenCleanupOnClose::UndoEnter"),
        "closing during a fullscreen enter does not undo it"
    );
    assert!(delegate.contains("fn set_maximized_records_every_request_while_fullscreen_is_pending("));
}

#[test]
fn wayland_outputs_give_their_logical_size() {
    let wayland = text("src/platform/wayland.rs");
    assert!(wayland.contains("fn logical_size(&self) -> Option<(u32, u32)>;"));
    assert!(wayland.contains("fn has_fractional_scaling(&self) -> bool;"));
    let output = text("src/platform_impl/linux/wayland/output.rs");
    assert!(output.contains("with_output_info(|info| info.logical_size)"));
}

#[test]
fn android_backend_adds_only_an_empty_reset_ime() {
    let android = text("src/platform_impl/android/mod.rs");
    assert!(android.contains("pub fn reset_ime(&self) {}"));
    assert!(!android.contains("pending_dispatch"));
    assert!(!android.contains("ime_startup"));
}

#[test]
fn x11_tool_windows_skip_the_taskbar_and_name_their_owner() {
    let attributes = text("src/platform/x11.rs");
    assert!(attributes.contains("fn with_skip_taskbar(self, skip: bool) -> Self"));
    assert!(attributes.contains("fn with_transient_for(self, parent_window_id: XWindow) -> Self"));
    let window = text("src/platform_impl/linux/x11/window.rs");
    assert!(
        window.contains("fn set_skip_taskbar_state("),
        "the X11 window never writes _NET_WM_STATE_SKIP_TASKBAR"
    );
    assert!(window.contains("WM_TRANSIENT_FOR"));
    assert!(window.contains("fn tool_window_properties_are_written_before_the_map("));
}

#[test]
fn the_kde_blur_protocol_is_not_vendored() {
    let manifest = text("Cargo.toml");
    assert!(!manifest.contains("wayland-kde-blur"));
    assert_no_protocol_xml(&vendor());
}

#[test]
fn the_workspace_patches_winit_to_the_vendored_crate() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.toml");
    let manifest = fs::read_to_string(&root).unwrap_or_else(|err| panic!("{}: {err}", root.display()));
    assert!(
        manifest.contains("winit = { path = \"vendor/winit\" }"),
        "the workspace does not patch winit"
    );
}

/// The iOS backend has a scene life cycle, marked text and orientation changes on open windows.
/// UIKit is only on the Mac, so the behavior is checked in the Simulator; this keeps a winit
/// update from dropping the wiring.
#[test]
fn kib_ios_lifecycle_platform_vendored_ios_backend_is_wired() {
    let optional = |name: &str| fs::read_to_string(vendor().join(name)).unwrap_or_default();
    let scene = optional("src/platform_impl/ios/scene.rs");
    for method in [
        "scene:willConnectToSession:options:",
        "sceneDidDisconnect:",
        "sceneDidBecomeActive:",
        "sceneWillResignActive:",
        "sceneWillEnterForeground:",
        "sceneDidEnterBackground:",
    ] {
        assert!(scene.contains(method), "the scene delegate has no {method}");
    }
    assert!(text("src/platform_impl/ios/event_loop.rs").contains("scene::register("));
    let input = optional("src/platform_impl/ios/text_input.rs");
    for method in ["setMarkedText:selectedRange:", "unmarkText", "markedTextRange"] {
        assert!(input.contains(method), "the text input client has no {method}");
    }
    let controller = text("src/platform_impl/ios/view_controller.rs");
    assert!(controller.contains("setNeedsUpdateOfSupportedInterfaceOrientations"));
}
