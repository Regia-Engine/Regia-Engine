// SPDX-License-Identifier: MPL-2.0
//! `--no-update-check` (ADR-16006): with the flag a mock update endpoint sees zero requests;
//! without it, one. One test in this binary: the switch is process-wide.
#![cfg(feature = "test-support")]

use std::sync::Arc;
use std::time::Duration;

use regia_update::install::InstallLayout;
use regia_update::test_server::TestServer;
use regia_update::{Checker, DEFAULT_CONTEXT, StaticUrl, Trust, UpdateSettings, Updates};
use semver::Version;

fn settings(root: &std::path::Path, url: &str) -> UpdateSettings {
    let key = regia_update::sign::SigningKey::from_seed(&[9u8; 32]).unwrap_or_else(|err| panic!("{err}"));
    UpdateSettings {
        source: Arc::new(StaticUrl::new(url).unwrap_or_else(|err| panic!("{err:?}"))),
        trust: Trust::from_key_texts(&[&key.public_key_text()], DEFAULT_CONTEXT)
            .unwrap_or_else(|err| panic!("{err}")),
        checker: Checker::new(Duration::from_secs(120)).thread_name("no-update-check"),
        layout: InstallLayout::new("Partner Game", "partner-game-launch", "partner-game"),
        root: root.to_path_buf(),
        current: Version::new(0, 2, 0),
        launcher: Version::new(0, 2, 0),
        check_on_start: true,
    }
}

/// Runs one app with `UpdatePlugin` (check on start) until any check it started has finished;
/// with `manual`, then asks for one more check by hand (what the agent's `update.check` does).
fn run_app(root: &std::path::Path, url: &str, manual: bool) -> u32 {
    let mut app = regia_app::App::new();
    app.add_plugins(regia_update::UpdatePlugin::new(settings(root, url)));
    app.update();
    // A finished check, not a deadline, ends the loop; the counter bounds a broken check thread.
    let mut frames = 0u64;
    while app.world().resource::<Updates>().checking() {
        frames += 1;
        assert!(frames < 50_000_000, "the check never finished");
        app.update();
        std::thread::yield_now();
    }
    let mut updates = app.world_mut().resource_mut::<Updates>();
    if manual && updates.start_check() {
        while updates.checking() {
            updates.poll();
            std::thread::yield_now();
        }
    }
    updates.checks()
}

#[test]
fn with_the_flag_the_mock_endpoint_sees_zero_requests_and_without_it_one() {
    let root = regia_test_utils::unique_temp_dir("no-update-check");
    let server = TestServer::start().unwrap_or_else(|err| panic!("{err}"));
    server.put("/manifest.sig", b"not a manifest".to_vec());
    let url = server.url("/manifest.sig");

    regia_core::update_check::apply_launch_args(["game"].iter().map(|s| (*s).to_owned()));
    assert!(!regia_core::update_check::disabled());
    assert_eq!(run_app(&root, &url, false), 1, "the check on start");
    let without = server.requests().len();
    assert_eq!(
        without,
        1,
        "one request without the flag: {:?}",
        server.requests()
    );

    let flag_seen = regia_core::update_check::apply_launch_args(
        ["game", regia_core::update_check::NO_UPDATE_CHECK_FLAG]
            .iter()
            .map(|s| (*s).to_owned()),
    );
    assert!(flag_seen);
    assert!(regia_core::update_check::disabled());
    // Neither the check on start nor one asked for by hand starts.
    assert_eq!(run_app(&root, &url, true), 0, "no check starts");
    assert_eq!(
        server.requests().len(),
        without,
        "zero requests with --no-update-check"
    );
}
