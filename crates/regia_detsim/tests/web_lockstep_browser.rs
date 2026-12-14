// SPDX-License-Identifier: MPL-2.0
//! The browser check behind the browser proof rows (spec 141 § 9, ADR-11509): a row label names its
//! browser (`safari-single`, `edge-single-windows`), and `serve` / `adopt` refuse a row whose user agent
//! is another browser, so a Chrome capture can never complete the `safari-single` row and an engine
//! shell (`jsc`) can never stand in for a browser. The user agents below are the ones the proof rows
//! actually recorded, plus Safari's documented desktop form.

use regia_detsim::web_lockstep::{BrowserFamily, check_row_browser, label_browser, ua_browser};

const CHROME_LINUX: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/151.0.7922.34 Safari/537.36";
const CHROME_MAC: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/151.0.7922.34 Safari/537.36";
const CHROME_WINDOWS: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/158.0.0.0 Safari/537.36";
const EDGE_WINDOWS: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/158.0.0.0 Safari/537.36 Edg/158.0.0.0";
const FIREFOX_MAC: &str =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10.15; rv:161.0) Gecko/20100101 Firefox/161.0";
const SAFARI_MAC: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/27.2 Safari/605.1.15";
const JSC_SHELL: &str =
    "jsc shell, JavaScriptCore of Safari 27.2 (Safari 27.2 (21625.2.8.18.4)), macOS 26.6 arm64 Apple M5";

#[test]
fn web_lockstep_row_browser_family_from_label() {
    assert_eq!(label_browser("chrome-single"), Some(BrowserFamily::Chrome));
    assert_eq!(
        label_browser("chrome-threaded-macos-arm64"),
        Some(BrowserFamily::Chrome)
    );
    assert_eq!(label_browser("edge-single-windows"), Some(BrowserFamily::Edge));
    assert_eq!(label_browser("firefox-threaded"), Some(BrowserFamily::Firefox));
    assert_eq!(label_browser("safari-single"), Some(BrowserFamily::Safari));
    assert_eq!(label_browser("safari-threaded"), Some(BrowserFamily::Safari));
    // Not browser rows: native drivers and engine shells name no browser.
    assert_eq!(label_browser("native-x86_64"), None);
    assert_eq!(label_browser("native-aarch64"), None);
    assert_eq!(label_browser("jsc-shell"), None);
    assert_eq!(label_browser("jsc-shell-threaded"), None);
    // The browser is the first word only, and words match whole.
    assert_eq!(label_browser("native-safari"), None);
    assert_eq!(label_browser("safarix-single"), None);
    assert_eq!(BrowserFamily::Safari.as_str(), "safari");
}

#[test]
fn web_lockstep_row_browser_reads_recorded_user_agents() {
    for ua in [CHROME_LINUX, CHROME_MAC, CHROME_WINDOWS] {
        assert_eq!(ua_browser(ua), Some(BrowserFamily::Chrome), "{ua}");
    }
    // Edge's user agent also carries the Chrome and Safari tokens; `Edg/` decides.
    assert_eq!(ua_browser(EDGE_WINDOWS), Some(BrowserFamily::Edge));
    assert_eq!(ua_browser(FIREFOX_MAC), Some(BrowserFamily::Firefox));
    // Chrome's user agent carries `Safari/` too; Safari's has `Version/` and no Chrome token.
    assert_eq!(ua_browser(SAFARI_MAC), Some(BrowserFamily::Safari));
    assert_eq!(ua_browser(JSC_SHELL), None);
    assert_eq!(ua_browser("unknown"), None);
    assert_eq!(ua_browser(""), None);
}

#[test]
fn web_lockstep_row_browser_accepts_the_named_browser() {
    let rows = [
        ("chrome-single", CHROME_LINUX),
        ("chrome-threaded", CHROME_LINUX),
        ("chrome-single-macos-arm64", CHROME_MAC),
        ("chrome-single-windows", CHROME_WINDOWS),
        ("edge-single-windows", EDGE_WINDOWS),
        ("firefox-single", FIREFOX_MAC),
        ("firefox-threaded", FIREFOX_MAC),
        ("safari-single", SAFARI_MAC),
        ("safari-threaded", SAFARI_MAC),
        // A label that names no browser is not checked here (its own rules apply).
        ("jsc-shell", JSC_SHELL),
        ("native-x86_64", "native"),
    ];
    for (label, ua) in rows {
        assert_eq!(check_row_browser(label, ua), Ok(()), "{label}: {ua}");
    }
}

#[test]
fn web_lockstep_row_browser_refuses_another_browser() {
    let rows = [
        // The case this check exists for: a capture from another engine filling a Safari row.
        ("safari-single", CHROME_MAC, Some(BrowserFamily::Chrome)),
        ("safari-threaded", FIREFOX_MAC, Some(BrowserFamily::Firefox)),
        ("safari-single", JSC_SHELL, None),
        ("safari-single", "unknown", None),
        ("chrome-single", EDGE_WINDOWS, Some(BrowserFamily::Edge)),
        ("edge-single-windows", CHROME_WINDOWS, Some(BrowserFamily::Chrome)),
        ("firefox-single", CHROME_LINUX, Some(BrowserFamily::Chrome)),
        ("chrome-threaded", SAFARI_MAC, Some(BrowserFamily::Safari)),
    ];
    for (label, ua, found) in rows {
        let err = check_row_browser(label, ua).expect_err(label);
        assert_eq!(err.label, label);
        assert_eq!(Some(err.expected), label_browser(label));
        assert_eq!(err.found, found, "{label}: {ua}");
        assert_eq!(err.ua, ua);
        let text = err.to_string();
        assert!(
            text.contains(label) && text.contains(err.expected.as_str()),
            "{text}"
        );
    }
}
