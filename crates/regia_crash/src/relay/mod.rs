// SPDX-License-Identifier: MPL-2.0
//! Opt-in log sharing with the Regia team (`docs/specs/28-log-contract.md` § 10, ADR-10631).
//!
//! Nothing here sends anything unless the user said yes. The answer lives in the user's Regia
//! config ([`consent`]); no answer, a damaged file and an unsupported platform all read as "no".
//! `regia logs send` sends one report on demand after the user saw what it holds.
//!
//! A report is a ZIP of Regia's own session logs and crash reports (an allowlist of names in two
//! folders, [`bundle`]), every byte through [`scrub::Scrubber`] first, posted as
//! `multipart/form-data` ([`multipart`]) to the relay. Reports that cannot be sent now wait in an
//! on-disk [`outbox`] and are retried with backoff on later launches. Packaged games never call
//! this module.
//!
//! Tests point [`RELAY_URL_ENV`] at a loopback mock server; no test contacts the real relay.

pub mod bundle;
pub mod consent;
pub mod multipart;
pub mod outbox;
pub mod paths;
pub mod scrub;
pub mod send;
mod zip;

#[cfg(test)]
mod tests;

/// The relay's address.
pub const RELAY_URL: &str = "https://regiaengine.com/api/logs";

/// Overrides [`RELAY_URL`] (tests and local relay development only; not a user setting).
pub const RELAY_URL_ENV: &str = "REGIA_LOG_URL";

/// The largest report ZIP the relay takes: 9.5 MiB.
pub const MAX_ZIP_BYTES: u64 = 9_961_472;

/// The longest one-line `summary` the relay takes, in characters.
pub const MAX_SUMMARY_CHARS: usize = 300;

/// The longest `tester` login the relay takes, in characters.
pub const MAX_TESTER_CHARS: usize = 40;

/// The `app` value Regia sends.
pub const APP: &str = "regia";

/// Why a report is sent: the relay's `reason` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Reason {
    /// A crash report the previous run left.
    Crash,
    /// A job (cook, bake, package) failed. Reserved: accepted by the relay, not sent automatically yet.
    FailedJob,
    /// A hang report (a crash report whose headline is `hang`).
    Stall,
    /// The previous editor run did not finish and left no report.
    Unclean,
    /// New log lines since the last report. Reserved.
    Periodic,
    /// The app quit. Reserved.
    Quit,
    /// The user asked (`regia logs send`, `logs.send`).
    Manual,
}

impl Reason {
    /// Every reason, in the relay's order.
    pub const ALL: [Self; 7] = [
        Self::Crash,
        Self::FailedJob,
        Self::Stall,
        Self::Unclean,
        Self::Periodic,
        Self::Quit,
        Self::Manual,
    ];

    /// The relay's token (`crash`, `failed-job`, …).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Crash => "crash",
            Self::FailedJob => "failed-job",
            Self::Stall => "stall",
            Self::Unclean => "unclean",
            Self::Periodic => "periodic",
            Self::Quit => "quit",
            Self::Manual => "manual",
        }
    }

    /// Parses a relay token.
    #[must_use]
    pub fn parse(token: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|reason| reason.as_str() == token)
    }
}

/// The relay's `platform` for this build: `linux`, `windows` or `macos`. `None` everywhere else
/// (FreeBSD, Android, iOS, the web): log sharing is not offered there.
#[must_use]
pub fn platform() -> Option<&'static str> {
    if cfg!(target_os = "linux") {
        Some("linux")
    } else if cfg!(target_os = "windows") {
        Some("windows")
    } else if cfg!(target_os = "macos") {
        Some("macos")
    } else {
        None
    }
}

/// Whether log sharing is offered on this platform at all.
#[must_use]
pub fn supported() -> bool {
    platform().is_some()
}

/// The engine version as the relay takes it: 1 to 40 characters of `[0-9A-Za-z.+_-]`; other
/// characters become `_`.
#[must_use]
pub fn version() -> String {
    relay_version(env!("CARGO_PKG_VERSION"))
}

/// [`version`] for any input (tests).
#[must_use]
pub fn relay_version(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(40)
        .collect();
    if clean.is_empty() { "0".to_owned() } else { clean }
}

/// The `User-Agent` the relay asks for: `regia/<version>`, nothing that names the machine.
#[must_use]
pub fn user_agent() -> String {
    format!("{APP}/{}", version())
}

/// The relay address: [`RELAY_URL_ENV`] when set and not empty, else [`RELAY_URL`].
#[must_use]
pub fn relay_url() -> String {
    std::env::var(RELAY_URL_ENV)
        .ok()
        .filter(|url| !url.trim().is_empty())
        .unwrap_or_else(|| RELAY_URL.to_owned())
}

/// Seconds since the Unix epoch (0 when the clock is before it).
#[must_use]
pub fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// [`relay_url`] for people: `scheme://host` only (no path, query or credentials).
#[must_use]
pub fn relay_url_display() -> String {
    let url = relay_url();
    let Some((scheme, rest)) = url.split_once("://") else {
        return "<invalid url>".to_owned();
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or("");
    format!("{scheme}://{host}")
}
