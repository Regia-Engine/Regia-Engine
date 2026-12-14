// SPDX-License-Identifier: MPL-2.0
//! Real headless-Chrome verification of the browser_frames fixture. No GPU or golden involved.
//! Set REGIA_WEB_GAMES_REQUIRE_BROWSER=1 to refuse a missing artifact or browser.

#![cfg(not(target_arch = "wasm32"))]

use std::path::PathBuf;

#[path = "../../../tools/web_browser_driver.rs"]
mod browser;

#[test]
fn real_browser_runs_fixed_frames_scoped_jobs_and_cooperative_task() {
    let required = std::env::var("REGIA_WEB_GAMES_REQUIRE_BROWSER").as_deref() == Ok("1");
    let dist = std::env::var_os("REGIA_WEB_GAMES_FOUNDATION_DIST").map(PathBuf::from);
    let chrome = std::env::var_os("REGIA_HEADLESS_CHROME").map(PathBuf::from);
    let (Some(dist), Some(chrome)) = (dist, chrome) else {
        assert!(
            !required,
            "set REGIA_WEB_GAMES_FOUNDATION_DIST and REGIA_HEADLESS_CHROME"
        );
        eprintln!("browser foundation not run: dist/browser not configured");
        return;
    };
    let profile = regia_test_utils::TempDir::new("web-games-foundation-chrome");
    let result = browser::run(
        &chrome,
        dist,
        "browser_frames",
        include_bytes!("browser_frames.html"),
        "",
        &["--disable-gpu"],
        profile.path(),
    );
    assert_eq!(result.as_deref(), Ok("ok:120,120,120,6,42"));
}
