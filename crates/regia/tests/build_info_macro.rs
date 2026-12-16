// SPDX-License-Identifier: MPL-2.0
//! `regia::build_info!()` expands in the calling crate and fills the crash identity the engine's
//! compile-time variables left unset.

#[test]
fn build_info_reads_the_calling_crate() {
    let game = regia::build_info!();
    assert_eq!(game.crate_name, env!("CARGO_CRATE_NAME"));
    assert_eq!(game.crate_name, "build_info_macro");
    assert_eq!(game.crate_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(game.build_version, option_env!("REGIA_BUILD_VERSION"));
    assert_eq!(game.git_hash, option_env!("REGIA_GIT_HASH"));
}

#[test]
fn registered_game_version_reaches_detect() {
    let game = regia::platform::crash::GameBuild {
        crate_version: "4.2.0",
        ..regia::build_info!()
    };
    assert!(regia::platform::crash::register_game_build(game));
    assert_eq!(regia::platform::crash::game_build(), Some(game));
    let detected = regia::platform::crash::BuildInfo::detect();
    if option_env!("REGIA_BUILD_VERSION").is_none() {
        assert_eq!(detected.version, "4.2.0");
    }
    assert_ne!(detected.version, "unknown");
    let other = regia::platform::crash::GameBuild {
        crate_version: "5.0.0",
        ..game
    };
    assert!(!regia::platform::crash::register_game_build(other));
    assert_eq!(regia::platform::crash::game_build(), Some(game));
}
