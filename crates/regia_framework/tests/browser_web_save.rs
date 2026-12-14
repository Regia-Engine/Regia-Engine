// SPDX-License-Identifier: MPL-2.0
//! Real headless-Chrome run of the browser save fixture (spec 141 § 8, ADR-11335): the commit
//! protocol on actual IndexedDB transactions and OPFS files, and the page lifecycle listeners
//! on browser-dispatched events. No GPU or golden involved.
//! Set REGIA_WEB_GAMES_REQUIRE_BROWSER=1 to refuse a missing artifact or browser.

#![cfg(not(target_arch = "wasm32"))]

use std::path::PathBuf;

#[path = "../../../tools/web_browser_driver.rs"]
mod browser;

/// Runs the fixture page in headless Chrome with `query`; `None` when the browser run is not
/// configured (refused instead when REGIA_WEB_GAMES_REQUIRE_BROWSER=1).
fn run_fixture(query: &str) -> Option<Result<String, String>> {
    let required = std::env::var("REGIA_WEB_GAMES_REQUIRE_BROWSER").as_deref() == Ok("1");
    let dist = std::env::var_os("REGIA_WEB_SAVE_DIST").map(PathBuf::from);
    let chrome = std::env::var_os("REGIA_HEADLESS_CHROME").map(PathBuf::from);
    let (Some(dist), Some(chrome)) = (dist, chrome) else {
        assert!(!required, "set REGIA_WEB_SAVE_DIST and REGIA_HEADLESS_CHROME");
        eprintln!("browser save probe not run: dist/browser not configured");
        return None;
    };
    let profile = regia_test_utils::TempDir::new("web-save-chrome");
    Some(browser::run(
        &chrome,
        dist,
        "browser_web_save",
        include_bytes!("browser_web_save.html"),
        query,
        &["--disable-gpu"],
        profile.path(),
    ))
}

#[test]
fn web_save_real_browser_idb_and_opfs() {
    if let Some(result) = run_fixture("") {
        assert_eq!(result.as_deref(), Ok("ok:browser_indexeddb:5,browser_opfs:5"));
    }
}

/// The engine's page listeners on real browser events: 50 pagehide/freeze/resume/pageshow/
/// visibilitychange/blur cycles (persisted alternating) queue in order and fold into exactly one
/// suspend and one resume each; removed listeners queue nothing.
#[test]
fn web_page_lifecycle_real_browser() {
    if let Some(result) = run_fixture("lifecycle") {
        assert_eq!(result.as_deref(), Ok("ok:page_lifecycle:50"));
    }
}

/// A real back/forward-cache trip: the page navigates away and calls `history.back()`, so the
/// browser itself fires pagehide/pageshow (`persisted`) and whatever visibilitychange and
/// freeze/resume it sends; the engine's listeners must fold them into exactly one suspend, one
/// resume and one restore that reuses the device. A browser that reloads the page instead of
/// restoring it reports `nobfcache:<its notRestoredReasons>`, which passes with a note unless
/// REGIA_WEB_REQUIRE_BFCACHE=1.
#[test]
fn web_page_bfcache_real_navigation() {
    let Some(result) = run_fixture("bfcache") else {
        return;
    };
    let result = result.unwrap_or_else(|error| panic!("back/forward-cache probe did not finish: {error}"));
    eprintln!("back/forward-cache probe: {result}");
    let required = std::env::var("REGIA_WEB_REQUIRE_BFCACHE").as_deref() == Ok("1");
    if result.starts_with("nobfcache:") && !required {
        eprintln!(
            "the browser reloaded the page instead of restoring it; REGIA_WEB_REQUIRE_BFCACHE=1 refuses this"
        );
        return;
    }
    assert!(result.starts_with("ok:page_bfcache:1:"), "{result}");
}
