// SPDX-License-Identifier: MPL-2.0
//! Which browser a proof row ran in (spec 141 § 9, ADR-11509).
//!
//! The proof needs a row per browser engine, and the row's label names it (`safari-single`,
//! `edge-single-windows`). The ledger only carries the label, so the driver checks, when it writes a
//! browser row, that the user agent the page reported is that browser: a Chrome capture cannot complete
//! the `safari-single` row, and an engine-shell capture (`jsc`), which reports no browser user agent,
//! cannot stand in for any browser row.
//!
//! [`label_browser`] reads the label's first `-`-separated word (`chrome`, `edge`, `firefox`,
//! `safari`); any other first word (`native`, `jsc`) names no browser and is not checked here.
//! [`ua_browser`] follows the token rules of MDN's "Browser detection using the user agent" page:
//! Chromium-based browsers also carry the `Chrome/` and `Safari/` tokens, so the more specific token
//! decides (`Edg/` before `Chrome/`, `Chrome/` before `Safari/`), and Safari is `Safari/` plus `Version/`
//! with no Chromium token. iOS browsers that brand another engine (`CriOS/`, `FxiOS/`, `EdgiOS/`) and
//! Opera (`OPR/`) are no family here: their rows need their own label words first.
//!
//! A user agent is what the page reports, not an attestation; the check stops mistakes (a wrong
//! browser command, a capture adopted under the wrong label), not someone forging a row on purpose.

use std::fmt;

/// The browser families the proof rows name (spec 141 § 9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserFamily {
    /// Google Chrome or a Chromium build (including `chrome-headless-shell`).
    Chrome,
    /// Microsoft Edge (Chromium-based).
    Edge,
    /// Mozilla Firefox.
    Firefox,
    /// Apple Safari.
    Safari,
}

impl BrowserFamily {
    /// The label word: `chrome`, `edge`, `firefox` or `safari`.
    pub fn as_str(self) -> &'static str {
        match self {
            BrowserFamily::Chrome => "chrome",
            BrowserFamily::Edge => "edge",
            BrowserFamily::Firefox => "firefox",
            BrowserFamily::Safari => "safari",
        }
    }
}

impl fmt::Display for BrowserFamily {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The browser a row label names: its first `-`-separated word, when that is `chrome`, `edge`,
/// `firefox` or `safari`; `None` for native and engine-shell rows.
pub fn label_browser(label: &str) -> Option<BrowserFamily> {
    match label.split('-').next() {
        Some("chrome") => Some(BrowserFamily::Chrome),
        Some("edge") => Some(BrowserFamily::Edge),
        Some("firefox") => Some(BrowserFamily::Firefox),
        Some("safari") => Some(BrowserFamily::Safari),
        _ => None,
    }
}

/// The browser family a user agent string names, or `None` when it names none of them (an engine
/// shell, `unknown`, an iOS browser branding another engine, Opera).
pub fn ua_browser(ua: &str) -> Option<BrowserFamily> {
    let has = |token: &str| ua.contains(token);
    if has("CriOS/") || has("FxiOS/") || has("EdgiOS/") || has("OPR/") {
        None
    } else if has("Edg/") || has("EdgA/") {
        Some(BrowserFamily::Edge)
    } else if has("Firefox/") && !has("Seamonkey/") {
        Some(BrowserFamily::Firefox)
    } else if has("Chrome/") || has("Chromium/") {
        // `HeadlessChrome/` contains `Chrome/`.
        Some(BrowserFamily::Chrome)
    } else if has("Safari/") && has("Version/") {
        Some(BrowserFamily::Safari)
    } else {
        None
    }
}

/// A browser row whose user agent is not the browser its label names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowBrowserMismatch {
    /// The row label.
    pub label: String,
    /// The browser the label names.
    pub expected: BrowserFamily,
    /// The browser the user agent names (`None`: no browser, for example an engine shell).
    pub found: Option<BrowserFamily>,
    /// The user agent as reported.
    pub ua: String,
}

impl fmt::Display for RowBrowserMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let found = self.found.map_or("no browser", BrowserFamily::as_str);
        write!(
            f,
            "row {} names {} but its user agent is {found} ({:?})",
            self.label, self.expected, self.ua
        )
    }
}

impl std::error::Error for RowBrowserMismatch {}

/// Refuse a browser row (a label [`label_browser`] recognizes) whose user agent names another
/// browser or none. Labels that name no browser pass unchecked.
pub fn check_row_browser(label: &str, ua: &str) -> Result<(), RowBrowserMismatch> {
    let Some(expected) = label_browser(label) else {
        return Ok(());
    };
    let found = ua_browser(ua);
    if found == Some(expected) {
        Ok(())
    } else {
        Err(RowBrowserMismatch {
            label: label.to_owned(),
            expected,
            found,
            ua: ua.to_owned(),
        })
    }
}
