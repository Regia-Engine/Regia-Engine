// SPDX-License-Identifier: MPL-2.0
//! PO-217: `hot_reload.rs` calls `regia_asset::hot_reload`, which is not compiled on Android.
//! The integration test must carry a crate-level `cfg` so `cargo ndk --tests` skips it
//! (ADR-10643). This file itself does not touch that module, so it still compiles on Android.

#[test]
fn terrain_hot_reload_is_cfg_gated_off_android() {
    let src = include_str!("hot_reload.rs");
    assert!(
        src.lines()
            .any(|line| line.trim() == "#![cfg(not(target_os = \"android\"))]"),
        "PO-217: tests/hot_reload.rs must be cfg-gated off Android"
    );
}
