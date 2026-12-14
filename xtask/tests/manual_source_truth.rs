// SPDX-License-Identifier: MPL-2.0
//! Source checks for the manual's platform, launcher and validation guidance.
//!
//! This std-only test can also run with `rustc --test`, without building the manual generator.
//! It neither reads nor writes generated manual files.

const INTRODUCTION: &str = include_str!("../../book/introduction.md");
const INSTALL: &str = include_str!("../../book/start/install.md");
const RUNNING: &str = include_str!("../../book/start/running.md");
const GETTING_STARTED: &str = include_str!("../../book/getting-started.md");
const PROTOCOL: &str = include_str!("../../book/user-guide/agent-protocol.md");
const ASSISTANT_SETUP: &str = include_str!("../../book/start/assistant-setup.md");
const MACOS: &str = include_str!("../../book/user-guide/macos.md");

#[test]
fn introduction_lists_shipping_apple_silicon_runtime_and_editor() {
    // The platform label may be a plain cell or a link to the macOS guide page.
    let row = INTRODUCTION
        .lines()
        .find(|line| line.starts_with("| macOS") || line.starts_with("| [macOS]"))
        .expect("macOS platform row");
    for required in ["Apple Silicon", "13", "yes", "Metal"] {
        assert!(row.contains(required), "macOS row must include {required}");
    }
    assert!(!row.contains("testing only"));
    assert!(!row.contains("not verified"));
    assert!(INTRODUCTION.contains("aarch64-apple-darwin"));
    assert!(INTRODUCTION.contains(".dmg"));
    assert!(INTRODUCTION.contains("ad-hoc signed"));
}

#[test]
fn introduction_distinguishes_rust_authoring_from_binary_assets_and_ffi() {
    assert!(
        INTRODUCTION.contains("media codecs"),
        "the language overview must acknowledge codec dependencies"
    );
    assert!(INTRODUCTION.contains("binary"));
    assert!(!INTRODUCTION.contains("written entirely in Rust"));
    assert!(!INTRODUCTION.contains("Everything the engine stores is diffable text"));
    assert!(!INTRODUCTION.contains("Every agent change is undoable"));
}

#[test]
fn introduction_explains_ignored_snippets_and_separate_example_checks() {
    for required in [
        "rust,ignore",
        "cargo xtask book-check",
        "cargo xtask agent-examples",
    ] {
        assert!(INTRODUCTION.contains(required), "missing {required}");
    }
    assert!(!INTRODUCTION.contains("Every code block marked `rust`"));
}

#[test]
fn introduction_scopes_image_reproducibility_to_reference_configuration() {
    assert!(!INTRODUCTION.contains("make two runs produce byte-identical screenshots"));
    assert!(INTRODUCTION.contains("reference backend"));
    assert!(INTRODUCTION.contains("seed"));
}

#[test]
fn install_has_native_macos_prerequisites_and_doctor_command() {
    for required in [
        "Apple Silicon",
        "macOS 13",
        "xcode-select --install",
        "rustup target add aarch64-apple-darwin",
        "regia doctor --platform macos",
        "Metal",
    ] {
        assert!(INSTALL.contains(required), "Mac setup is missing {required}");
    }
    assert!(!INSTALL.contains("verified on Windows in a virtual machine"));
}

#[test]
fn introductory_walkthroughs_route_macos_packaging_to_the_mac_guide() {
    for (name, page) in [("getting-started", GETTING_STARTED), ("running", RUNNING)] {
        assert!(page.contains("regia package --platform macos"), "{name}");
        assert!(page.contains(".dmg"), "{name}");
        assert!(page.contains("macos.md#package-a-game"), "{name}");
    }
}

#[test]
fn running_describes_the_generated_launchers_exit_status() {
    let launcher = include_str!("../../crates/regia_templates/templates/blank/launcher/src/main.rs");
    assert!(launcher.contains("fn main() -> ExitCode"));
    assert!(launcher.contains("AppExit::Error(code) => ExitCode::from(code.get())"));
    assert!(RUNNING.contains("returns the game's exit code"));
    assert!(!RUNNING.contains("ignores the value"));
    assert!(RUNNING.contains("Older launchers"));
}

#[test]
fn protocol_does_not_promise_undo_for_process_and_runtime_actions() {
    assert!(!PROTOCOL.contains("every agent action is observable, undoable and attributable"));
    assert!(PROTOCOL.contains("undo stack"));
    assert!(PROTOCOL.contains("Runtime actions"));
    assert!(PROTOCOL.contains("quit"));
}

#[test]
fn assistant_setup_scopes_undo_to_supported_editor_edits() {
    assert!(!ASSISTANT_SETUP.contains("every edit the assistant makes goes onto the editor's undo stack"));
    assert!(ASSISTANT_SETUP.contains("Runtime actions"));
    assert!(ASSISTANT_SETUP.contains("undo.md"));
}

#[test]
fn macos_packaging_guide_already_records_the_shipping_contract() {
    for required in [
        "shipping platform (ADR-8821)",
        "macOS 13",
        "regia package --platform macos",
        "aarch64-apple-darwin",
        "MACOSX_DEPLOYMENT_TARGET=13.0",
        "package_needs_macos_host",
        "ad-hoc",
        "notarized",
    ] {
        assert!(MACOS.contains(required), "missing shipping contract: {required}");
    }
}
