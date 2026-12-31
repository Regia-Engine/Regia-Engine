// SPDX-License-Identifier: MPL-2.0
//! Who may drive a browser game through the bridge (spec 141 § 10, ADR-11328).
//!
//! Four independent checks guard every call, on both sides of the devtools hop:
//!
//! 1. **Token.** A per-run random token ([`BridgeToken`]) minted by the native adapter. It reaches
//!    the page only through a devtools evaluation (`authorize`), never through a URL, a manifest,
//!    a cookie or storage, and the facade answers nothing before it is set.
//! 2. **Origin.** The selected page's origin must be on an explicit allowlist ([`OriginAllowlist`]);
//!    the facade also refuses a call stamped with an origin other than its own.
//! 3. **Frame.** The adapter targets one exact frame ([`FrameSelector`]); a call stamped for another
//!    frame is refused by the facade.
//! 4. **Permission.** The bridge holds a permission set (`read`, `play`), checked against the
//!    method's permission before the call leaves the native side.
//!
//! Listeners and devtools endpoints must be loopback ([`ensure_loopback`]).

use std::collections::BTreeSet;
use std::net::{IpAddr, SocketAddr};

use serde::{Deserialize, Serialize};

use crate::error::{BridgeError, DenyReason};

/// A per-run bridge token: 32 random bytes as 64 lowercase hex digits.
///
/// `Debug` and `Display` print `<redacted>`; [`BridgeToken::expose`] is the only way to read it.
#[derive(Clone, PartialEq, Eq)]
pub struct BridgeToken(String);

impl BridgeToken {
    /// A fresh random token (native only: the adapter mints it, the page never does).
    #[cfg(not(target_arch = "wasm32"))]
    #[must_use]
    pub fn generate() -> Self {
        let a = uuid::Uuid::new_v4();
        let b = uuid::Uuid::new_v4();
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut hex = String::with_capacity(64);
        for byte in a.as_bytes().iter().chain(b.as_bytes()) {
            hex.push(char::from(HEX[usize::from(byte >> 4)]));
            hex.push(char::from(HEX[usize::from(byte & 0xf)]));
        }
        Self(hex)
    }

    /// A token from its text form. Refuses anything but 32..=128 lowercase hex digits, so a
    /// guessable or empty token can never be configured.
    pub fn parse(text: &str) -> Result<Self, BridgeError> {
        let ok = (32..=128).contains(&text.len())
            && text
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if ok {
            Ok(Self(text.to_string()))
        } else {
            Err(BridgeError::invalid_params(
                "a bridge token is 32 to 128 lowercase hex digits",
            ))
        }
    }

    /// The token text, for the one devtools evaluation that authorizes the facade.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Constant-time comparison with a presented token (no early exit on the first difference).
    #[must_use]
    pub fn matches(&self, presented: &str) -> bool {
        let a = self.0.as_bytes();
        let b = presented.as_bytes();
        let mut diff = a.len() ^ b.len();
        for i in 0..a.len().max(b.len()) {
            let x = a.get(i).copied().unwrap_or(0);
            let y = b.get(i).copied().unwrap_or(0);
            diff |= usize::from(x ^ y);
        }
        diff == 0
    }
}

impl std::fmt::Debug for BridgeToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BridgeToken(<redacted>)")
    }
}

impl std::fmt::Display for BridgeToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

/// A web origin, normalized: `scheme://host[:port]`, lowercase, default ports dropped.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Origin(String);

impl Origin {
    /// Parses an origin or a full URL (`http://127.0.0.1:8080/game/index.html` gives
    /// `http://127.0.0.1:8080`). Only `http` and `https` are origins a game is served from;
    /// `null`, `file:`, `data:` and other opaque origins are refused.
    pub fn parse(text: &str) -> Result<Self, BridgeError> {
        let text = text.trim();
        let (scheme, rest) = text
            .split_once("://")
            .ok_or_else(|| BridgeError::invalid_params(format!("`{text}` is not an http(s) origin")))?;
        let scheme = scheme.to_ascii_lowercase();
        let default_port = match scheme.as_str() {
            "http" => "80",
            "https" => "443",
            _ => {
                return Err(BridgeError::invalid_params(format!(
                    "`{text}`: only http and https pages can be bridged"
                )));
            }
        };
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        // A browser reads `\` in an http(s) URL as `/`, so the host it sees would end there.
        if authority.is_empty() || authority.contains(['@', '\\']) {
            return Err(BridgeError::invalid_params(format!(
                "`{text}`: an origin needs a host and no user info"
            )));
        }
        let authority = authority.to_ascii_lowercase();
        // Split the port off, respecting bracketed IPv6 hosts.
        let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
            let (host, after) = stripped
                .split_once(']')
                .ok_or_else(|| BridgeError::invalid_params(format!("`{text}`: unterminated IPv6 host")))?;
            let port = match after.strip_prefix(':') {
                Some(port) => Some(port.to_string()),
                None if after.is_empty() => None,
                None => {
                    return Err(BridgeError::invalid_params(format!(
                        "`{text}`: only a port may follow an IPv6 host"
                    )));
                }
            };
            (format!("[{host}]"), port)
        } else {
            match authority.rsplit_once(':') {
                Some((host, port)) => (host.to_string(), Some(port.to_string())),
                None => (authority.clone(), None),
            }
        };
        if let Some(port) = &port
            && (port.is_empty() || port.parse::<u16>().is_err())
        {
            return Err(BridgeError::invalid_params(format!("`{text}`: bad port")));
        }
        let port = port.filter(|p| p != default_port);
        Ok(Self(match port {
            Some(port) => format!("{scheme}://{host}:{port}"),
            None => format!("{scheme}://{host}"),
        }))
    }

    /// The normalized text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The explicit list of page origins the bridge may attach to. Empty means nothing is allowed;
/// there is no wildcard.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OriginAllowlist(BTreeSet<Origin>);

impl OriginAllowlist {
    /// An allowlist of these origins (each parsed and normalized).
    pub fn new<'a>(origins: impl IntoIterator<Item = &'a str>) -> Result<Self, BridgeError> {
        let mut set = BTreeSet::new();
        for origin in origins {
            if origin.trim() == "*" {
                return Err(BridgeError::invalid_params(
                    "the bridge allowlist has no wildcard: list each origin",
                ));
            }
            set.insert(Origin::parse(origin)?);
        }
        Ok(Self(set))
    }

    /// Whether `origin` (an origin or URL) is allowed.
    #[must_use]
    pub fn allows(&self, origin: &str) -> bool {
        Origin::parse(origin).is_ok_and(|origin| self.0.contains(&origin))
    }

    /// The allowed origins, normalized.
    pub fn iter(&self) -> impl Iterator<Item = &Origin> {
        self.0.iter()
    }
}

/// Which frame of the selected page the bridge drives.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FrameSelector {
    /// The page's top-level frame.
    Top,
    /// The frame with this devtools frame id (CDP `Page.Frame.id`).
    Id {
        /// The devtools frame id.
        id: String,
    },
    /// The frame whose `name` attribute is this (WebDriver switches by index path; the adapter
    /// resolves the name to exactly one frame or refuses).
    Name {
        /// The frame's name.
        name: String,
    },
}

impl FrameSelector {
    /// The label stamped on every call and compared by the facade with its own frame label.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Top => "top".into(),
            Self::Id { id } => format!("id:{id}"),
            Self::Name { name } => format!("name:{name}"),
        }
    }
}

/// A permission the bridge can hold. A subset of the agent protocol's: the browser facade has no
/// scene editing, asset, tool, build or review methods.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BridgePermission {
    /// Read-only queries (discovery, status, expect, wait_until, screenshot).
    Read,
    /// Driving the game: pause, resume, fixed steps, input injection.
    Play,
}

impl BridgePermission {
    /// The permission's name (as in `.regia/agent.toml`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Play => "play",
        }
    }
}

/// Everything the native adapter checks before a call leaves for the browser.
#[derive(Clone, Debug)]
pub struct BridgePolicy {
    /// This run's token.
    pub token: BridgeToken,
    /// Page origins the bridge may drive.
    pub origins: OriginAllowlist,
    /// The frame it drives.
    pub frame: FrameSelector,
    /// Permissions the bridge's caller holds.
    pub permissions: BTreeSet<BridgePermission>,
}

impl BridgePolicy {
    /// Refuses a page whose origin is not allowlisted.
    pub fn check_origin(&self, page_url_or_origin: &str) -> Result<Origin, BridgeError> {
        let origin = Origin::parse(page_url_or_origin).map_err(|_| {
            BridgeError::denied(
                DenyReason::OriginNotAllowed,
                format!("page `{page_url_or_origin}` has no http(s) origin"),
            )
        })?;
        if self.origins.allows(origin.as_str()) {
            Ok(origin)
        } else {
            Err(BridgeError::denied(
                DenyReason::OriginNotAllowed,
                format!("origin `{}` is not on the bridge allowlist", origin.as_str()),
            ))
        }
    }

    /// Refuses a method whose permission the bridge does not hold.
    pub fn check_permission(&self, method: &str, needed: BridgePermission) -> Result<(), BridgeError> {
        if self.permissions.contains(&needed) {
            Ok(())
        } else {
            let mut err = BridgeError::denied(
                DenyReason::Permission,
                format!("`{method}` needs the `{}` permission", needed.name()),
            );
            err.insert("permission", serde_json::Value::String(needed.name().into()));
            Err(err)
        }
    }
}

/// Refuses a listener or devtools address that is not loopback (`127.0.0.0/8`, `::1`).
pub fn ensure_loopback(addr: &SocketAddr) -> Result<(), BridgeError> {
    if is_loopback_ip(addr.ip()) {
        Ok(())
    } else {
        Err(BridgeError::denied(
            DenyReason::NotLoopback,
            format!("{addr} is not a loopback address; the bridge never listens or attaches remotely"),
        ))
    }
}

/// Refuses a devtools or WebDriver URL whose host is not loopback. `localhost` is accepted only
/// as that literal name (no `*.localhost` or other names that DNS could point elsewhere). An authority
/// that another URL parser could read as a different host (text after a bracketed IPv6 host, a `\`) is
/// refused too.
pub fn ensure_loopback_url(url: &str) -> Result<(), BridgeError> {
    let host = url
        .split_once("://")
        .map(|(_, rest)| rest)
        .and_then(|rest| rest.split(['/', '?', '#']).next())
        .unwrap_or_default();
    let ambiguous = host.contains('\\');
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    let bare = if let Some(stripped) = host.strip_prefix('[') {
        match stripped.split_once(']') {
            Some((bare, after)) if after.is_empty() || after.starts_with(':') => bare,
            _ => "",
        }
    } else {
        host.rsplit_once(':').map_or(host, |(h, _)| h)
    };
    let ok = !ambiguous
        && (bare.eq_ignore_ascii_case("localhost") || bare.parse::<IpAddr>().is_ok_and(is_loopback_ip));
    if ok {
        Ok(())
    } else {
        Err(BridgeError::denied(
            DenyReason::NotLoopback,
            format!("devtools endpoint `{url}` is not on a loopback address"),
        ))
    }
}

fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins_normalize() {
        let cases = [
            (
                "http://127.0.0.1:8080/game/index.html?x#y",
                "http://127.0.0.1:8080",
            ),
            ("HTTP://LocalHost:80/", "http://localhost"),
            ("https://example.test:443", "https://example.test"),
            ("http://[::1]:9000/a", "http://[::1]:9000"),
        ];
        for (input, want) in cases {
            assert_eq!(Origin::parse(input).expect(input).as_str(), want);
        }
        for bad in [
            "null",
            "file:///x.html",
            "data:text/html,x",
            "http://",
            "http://u@h/",
            "http://h:99999",
            "http://[::1]x",
            "http://[::1]9000/a",
            "http://[::1].evil.test:80/",
            "http://h\\x/",
        ] {
            assert!(Origin::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn allowlist_has_no_wildcard_and_is_exact() {
        assert!(OriginAllowlist::new(["*"]).is_err());
        let list = OriginAllowlist::new(["http://127.0.0.1:8080"]).expect("list");
        assert!(list.allows("http://127.0.0.1:8080/index.html"));
        assert!(!list.allows("http://127.0.0.1:8081/index.html"));
        assert!(!list.allows("https://127.0.0.1:8080/"));
        assert!(!OriginAllowlist::default().allows("http://127.0.0.1:8080"));
    }

    #[test]
    fn token_is_random_hex_redacted_and_compared_exactly() {
        let a = BridgeToken::generate();
        let b = BridgeToken::generate();
        assert_ne!(a, b);
        assert_eq!(a.expose().len(), 64);
        assert!(BridgeToken::parse(a.expose()).is_ok());
        assert!(!format!("{a:?} {a}").contains(a.expose()));
        assert!(a.matches(a.expose()));
        assert!(!a.matches(b.expose()));
        assert!(!a.matches(&a.expose()[..63]));
        assert!(!a.matches(""));
        assert!(BridgeToken::parse("short").is_err());
        assert!(BridgeToken::parse(&"G".repeat(64)).is_err());
    }

    #[test]
    fn loopback_checks() {
        assert!(ensure_loopback(&"127.0.0.1:9222".parse().expect("addr")).is_ok());
        assert!(ensure_loopback(&"[::1]:9222".parse().expect("addr")).is_ok());
        assert!(ensure_loopback(&"0.0.0.0:9222".parse().expect("addr")).is_err());
        assert!(ensure_loopback(&"192.0.2.75:9222".parse().expect("addr")).is_err());
        for ok in [
            "ws://127.0.0.1:9222/devtools/page/AB",
            "http://localhost:4444",
            "ws://[::1]:9222/x",
        ] {
            assert!(ensure_loopback_url(ok).is_ok(), "{ok}");
        }
        for bad in [
            "ws://192.0.2.75:9222/devtools/page/AB",
            "http://evil.localhost:4444",
            "http://127.0.0.1.evil.test:4444",
            "ws://0.0.0.0:9222/",
            "http://localhost@evil.test/",
            "http://[::1].evil.test:4444/",
            "http://[::1]x",
            "http://evil.test\\@127.0.0.1:9222/",
        ] {
            assert!(ensure_loopback_url(bad).is_err(), "{bad}");
        }
    }
}
